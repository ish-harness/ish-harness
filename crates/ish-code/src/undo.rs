//! `/undo` checkpoints of the interactive session, taken with git plumbing only.
//!
//! A checkpoint records the workspace's files (tracked and untracked, not the ignored ones), byte
//! for byte whatever conversion git is set up for, and the repository's index as two trees,
//! written through temporary index files and kept
//! under a private ref (`refs/ish/undo/<session>`) so they are not garbage-collected, plus a copy
//! of the index file itself in the git folder. Taking one never changes the user's index, working
//! tree or stash list.
//!
//! A file that is no longer as such a call left it (another was moved into its place, or a command
//! changed it) is kept.
//!
//! `/undo` puts back the content of every file the checkpoint recorded and the index file as it
//! was (flags such as skip-worktree included). It deletes a path only when the session saw one of
//! the turn's own `write` or `edit` calls create it ([`Created`]): a new path it did not see
//! created (made by a command, or a file git ignored or a nested repository held when the
//! checkpoint was taken) is left in place and reported, never deleted. It never removes a folder
//! that stands where a recorded file was, and never the workspace folder.
//!
//! Only files and the index are restored: a commit the turn made, a branch it changed and a stash it pushed stay,
//! and `/undo` says so when `HEAD` moved.
//!
//! A `/undo` that could not restore everything says what it did and did not restore and keeps the
//! checkpoint, so it can be run again. A session keeps one checkpoint (the latest prompt's) and
//! deletes its ref and index copy when it ends. What a killed session left behind is deleted by a
//! later session once it is [`STALE_AFTER`] old.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// The author of the private checkpoint commits (they are never on a branch).
const AUTHOR: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "ish"),
    ("GIT_AUTHOR_EMAIL", "ish@localhost"),
    ("GIT_COMMITTER_NAME", "ish"),
    ("GIT_COMMITTER_EMAIL", "ish@localhost"),
];

/// Where the checkpoint refs live, one per session.
const REF_PREFIX: &str = "refs/ish/undo/";

/// The name of a session's index copy in the git folder: this, the session, [`INDEX_COPY_SUFFIX`].
const INDEX_COPY_PREFIX: &str = "ish-undo-";
const INDEX_COPY_SUFFIX: &str = ".index";
/// The end of the name of the file a live session holds locked, beside its index copy.
const OWNER_SUFFIX: &str = ".owner";
/// The end of the name of the index copy, and of the ref, of a checkpoint whose turn has not
/// started.
const NEXT_INDEX_SUFFIX: &str = ".next-index";
const NEXT_REF_SUFFIX: &str = ".next";
/// A file longer than this that has to be read is not copied into the repository for a
/// checkpoint, tracked or not.
const LARGEST_COPIED: u64 = 100 * 1024 * 1024;
/// What starts the name of the file `/undo` writes beside the one it replaces: this, the
/// session, `+`, [`unique`].
const BESIDE_PREFIX: &str = ".ish-undo-";
/// The folder of the temporary index files, in the git folder.
const TEMP_FOLDER: &str = "ish-undo-tmp";

/// The lock that says a session is there: no other session deletes its checkpoint while it is
/// held. The system releases it when the process ends, however it ends.
#[derive(Debug)]
struct Owner {
    path: PathBuf,
    _lock: std::fs::File,
}

impl Owner {
    fn of(path: PathBuf) -> Result<Option<Self>, String> {
        Self::taken(path, std::fs::File::lock)
    }

    /// The owner of the file at `path`, locked by `lock`.
    fn taken(
        path: PathBuf,
        lock: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> Result<Option<Self>, String> {
        let failed = |error: std::io::Error| format!("could not lock {}: {error}", path.display());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(failed)?;
        match lock(&file) {
            Ok(()) => Ok(Some(Self { path, _lock: file })),
            // No file locks here: the session's checkpoint is not protected from another
            // session's pruning, which only takes what is days old.
            Err(error) if no_locks(&error) => {
                let _ = std::fs::remove_file(&path);
                Ok(None)
            }
            Err(error) => Err(failed(error)),
        }
    }

    /// Whether a session holds the lock at `path`; a file that cannot be asked counts as held.
    fn held(path: &Path) -> bool {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(file) => file.try_lock().is_err(),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// How old another session's checkpoint must be before it is taken for a leftover and deleted.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Whether nothing is at `path` (a path that cannot be looked at counts as present).
fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Paths below the workspace that the session saw a `write` or `edit` call create.
/// What tells a file a call left from one put in its place: its length and modification time (a
/// rename keeps those of the file moved there).
type Stamp = (u64, Option<std::time::SystemTime>);

/// The stamp of the file at `path`, if a file is there.
fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|found| found.is_file())
        .map(|found| (found.len(), found.modified().ok()))
}

#[derive(Debug, Default)]
struct Created {
    /// Each file with its stamp as the latest call of the turn left it; `None` once another file
    /// was found in its place.
    files: BTreeMap<PathBuf, Option<Stamp>>,
    folders: BTreeSet<PathBuf>,
}

/// Records what the `write` and `edit` calls of the turn after a checkpoint create: the only
/// paths `/undo` may delete.
#[derive(Clone, Debug, Default)]
pub(crate) struct Recorder {
    created: Arc<Mutex<Created>>,
    /// The session's lock, taken with its first checkpoint.
    owner: Arc<Mutex<Option<Owner>>>,
    /// The files the latest checkpoint recorded, as they were seen, so that the next one does
    /// not read again what has not changed.
    cache: Arc<Mutex<Cache>>,
}

impl Recorder {
    /// A call is about to write the file `relative` below `root`. The returned watch records,
    /// when it is dropped (the call returned or was cancelled), the file and the folders above
    /// it that did not exist before the call and exist after it.
    pub(crate) fn watch(&self, root: &Path, relative: &Path) -> Watch {
        let mut missing = Vec::new();
        let inside = relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        if inside {
            // A file no longer as the turn left it is someone else's from now on.
            if let Some(left) = self.created().files.get_mut(relative) {
                let now = stamp(&root.join(relative));
                if now.is_some() && now != *left {
                    *left = None;
                }
            }
            let mut below = Some(relative);
            while let Some(path) = below {
                if path.as_os_str().is_empty() || !absent(&root.join(path)) {
                    break;
                }
                missing.push(path.to_path_buf());
                below = path.parent();
            }
        }
        Watch {
            recorder: self.clone(),
            root: root.to_path_buf(),
            target: inside.then(|| relative.to_path_buf()),
            missing,
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn created(&self) -> std::sync::MutexGuard<'_, Created> {
        self.created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What tells that a file is still the one that was read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    len: u64,
    modified: Option<std::time::SystemTime>,
    /// The file's number, change time and mode, where the system has them.
    identity: (u64, i64, i64, u32),
}

impl Seen {
    fn of(found: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (found.ino(), found.ctime(), found.ctime_nsec(), found.mode())
        };
        #[cfg(not(unix))]
        let identity = (0, 0, 0, 0);
        Self {
            len: found.len(),
            modified: found.modified().ok(),
            identity,
        }
    }

    /// Whether a later change could leave all this as it is: the file was written so recently
    /// that the next write may carry the same time.
    fn too_recent(&self) -> bool {
        self.modified.is_none_or(|modified| {
            modified
                .elapsed()
                .map_or(true, |age| age < std::time::Duration::from_secs(3))
        })
    }
}

/// Each recorded file by its name in the repository: as it was seen, and the id of its bytes.
type Cache = std::collections::HashMap<Vec<u8>, (Seen, String)>;

/// Whether an earlier reading of a file is trusted. Only Unix tells a file put in another's place
/// from it (its number and change time); elsewhere every file is read again.
const TRUSTS_CACHE: bool = cfg!(unix);

/// See [`Recorder::watch`].
pub(crate) struct Watch {
    recorder: Recorder,
    root: PathBuf,
    /// The file the call writes, when it is below the workspace.
    target: Option<PathBuf>,
    /// What was absent before the call: the file first (when it was absent), then its folders.
    missing: Vec<PathBuf>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut created = self.recorder.created();
        // A file the turn had created and this call rewrote.
        if let Some(target) = self.target.as_ref().filter(|_| self.missing.is_empty()) {
            if let Some(Some(left)) = created.files.get_mut(target) {
                if let Some(now) = stamp(&self.root.join(target)) {
                    *left = now;
                }
            }
        }
        for (position, path) in self.missing.drain(..).enumerate() {
            let path_now = self.root.join(&path);
            if position == 0 {
                if let Some(now) = stamp(&path_now) {
                    created.files.insert(path, Some(now));
                }
            } else if std::fs::symlink_metadata(path_now).is_ok_and(|found| found.is_dir()) {
                created.folders.insert(path);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Checkpoint {
    repo: PathBuf,
    /// The workspace folder: `/undo` changes nothing outside it and never removes it.
    workspace: PathBuf,
    /// The workspace from the repository's top (`""`, or `sub/folder/`).
    prefix: String,
    /// The tree of the workspace's files when the checkpoint was taken.
    files: String,
    /// The files that tree does not hold, with the reason: `/undo` leaves them alone.
    unrecorded: Vec<(Vec<u8>, String)>,
    reference: String,
    /// The repository's index file, and the copy taken of it (`had_index`: there was one).
    index_file: PathBuf,
    index_copy: PathBuf,
    had_index: bool,
    /// What `HEAD` named ([`head`]).
    head: String,
    folder_links: HashSet<Vec<u8>>,
    recorder: Recorder,
}

impl Checkpoint {
    /// The files the checkpoint does not hold, each with the reason.
    pub(crate) fn unrecorded(&self) -> impl Iterator<Item = (String, &str)> {
        self.unrecorded
            .iter()
            .map(|(name, reason)| (shown(name), reason.as_str()))
    }

    fn pathspec(&self) -> String {
        format!(":(top,literal){}", self.prefix)
    }
}

/// What a `/undo` did.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// Files whose recorded content was put back.
    pub(crate) restored: Vec<String>,
    /// Files and folders the turn created with `write` or `edit`, now deleted.
    pub(crate) removed: Vec<String>,
    /// Paths that are new since the checkpoint and were not seen created: left as they are.
    pub(crate) left: Vec<String>,
    /// What `/undo` does not restore, with the reason (running it again changes nothing here).
    pub(crate) skipped: Vec<(String, String)>,
    /// What could not be restored this time, with the reason: `/undo` can be run again.
    pub(crate) failed: Vec<(String, String)>,
    /// The index file was put back.
    pub(crate) index_restored: bool,
}

impl Report {
    /// Everything `/undo` restores was restored: the checkpoint is used up.
    pub(crate) fn complete(&self) -> bool {
        self.failed.is_empty()
    }

    /// The report for the terminal, one line per kind of outcome.
    pub(crate) fn text(&self) -> String {
        const SHOWN: usize = 10;
        let names = |paths: &[String]| {
            let mut shown = paths
                .iter()
                .take(SHOWN)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if paths.len() > SHOWN {
                shown.push_str(&format!(" and {} more", paths.len() - SHOWN));
            }
            shown
        };
        let reasons = |entries: &[(String, String)]| {
            entries
                .iter()
                .map(|(path, reason)| format!("  {path}: {reason}\n"))
                .collect::<String>()
        };
        let mut text = String::new();
        if !self.restored.is_empty() {
            text.push_str(&format!(
                "Restored {}: {}\n",
                self.restored.len(),
                names(&self.restored)
            ));
        }
        if !self.removed.is_empty() {
            text.push_str(&format!(
                "Removed {} the turn created: {}\n",
                self.removed.len(),
                names(&self.removed)
            ));
        }
        if self.index_restored {
            text.push_str("Restored the git index.\n");
        }
        if !self.left.is_empty() {
            text.push_str(&format!(
                "Left in place {} (new since the turn began, and not as a write or edit call of the turn left it): {}\n",
                self.left.len(),
                names(&self.left)
            ));
        }
        if !self.skipped.is_empty() {
            text.push_str("Not restored by /undo:\n");
            text.push_str(&reasons(&self.skipped));
        }
        if !self.failed.is_empty() {
            text.push_str("Could not be restored:\n");
            text.push_str(&reasons(&self.failed));
        }
        text
    }
}

/// A temporary index file, removed when dropped.
struct TempIndex(PathBuf);

impl TempIndex {
    /// The place of an index file that does not exist yet, in a folder of the repository's git
    /// folder that only its owner can look into: an index names every file of the workspace.
    fn new(repo: &Path) -> Result<Self, String> {
        let folder = git_path(repo, TEMP_FOLDER)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&folder)
            .map_err(|error| format!("could not create {}: {error}", folder.display()))?;
        Ok(Self(folder.join(unique())))
    }

    /// A copy of the repository's index (or no file, for a repository with no index yet).
    fn copy_of(repo: &Path, index: &Path) -> Result<Self, String> {
        let copy = Self::new(repo)?;
        match std::fs::copy(index, &copy.0) {
            // Some systems' copy keeps the source's time; an old one looks left behind.
            Ok(_) => date_now(&copy.0).map(|()| copy),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(copy),
            Err(error) => Err(format!("could not copy the git index: {error}")),
        }
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// Sets the file's modification time to now.
fn date_now(path: &Path) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|copy| copy.set_modified(std::time::SystemTime::now()))
        .map_err(|error| format!("could not date the copy of the git index: {error}"))
}

fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{next}", std::process::id())
}

thread_local! {
    /// Set while this thread's git commands run outside the terminal's process group.
    static DETACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, git started by this thread does not get the terminal's Ctrl-C.
struct Detached;

impl Detached {
    fn new() -> Self {
        DETACHED.set(true);
        Self
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        DETACHED.set(false);
    }
}

#[cfg(test)]
thread_local! {
    /// The git commands this thread has started.
    static GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Run once by this thread before it next stores files.
    static BEFORE_STORE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

const ENDED_BY_SIGNAL: &str = " was ended by a signal";

/// Whether the error is of a git command a signal ended.
pub(crate) fn ended_by_signal(error: &str) -> bool {
    error.ends_with(ENDED_BY_SIGNAL)
}

thread_local! {
    /// The token of the checkpoint this thread is taking.
    static CANCEL: std::cell::RefCell<Option<CancellationToken>> =
        const { std::cell::RefCell::new(None) };
}

/// While it lives, this thread starts no git command once the token is cancelled.
struct Cancellable;

impl Cancellable {
    fn new(token: &CancellationToken) -> Self {
        CANCEL.set(Some(token.clone()));
        Self
    }
}

impl Drop for Cancellable {
    fn drop(&mut self) {
        CANCEL.set(None);
    }
}

fn cancelled() -> bool {
    CANCEL.with_borrow(|token| token.as_ref().is_some_and(CancellationToken::is_cancelled))
}

/// Whether the file system answered that it has no file locks.
fn no_locks(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOLCK) {
        return true;
    }
    error.kind() == std::io::ErrorKind::Unsupported
}

/// Runs git in `dir` with `index` as its index file; stdout on success, else the error.
fn git(
    dir: &Path,
    index: Option<&TempIndex>,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let (output, written) = git_output(dir, index, args, input)?;
    // git's own failure says more than the broken pipe it leaves behind.
    if output.status.success() {
        written.map_err(|error| format!("could not write to git: {error}"))?;
        return Ok(output.stdout);
    }
    let name = args.first().copied().unwrap_or("");
    Err(if signalled(output.status) {
        format!("git {name}{ENDED_BY_SIGNAL}")
    } else {
        format!(
            "git {name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })
}

fn signalled(status: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    return std::os::unix::process::ExitStatusExt::signal(&status).is_some();
    #[cfg(not(unix))]
    {
        let _ = status;
        false
    }
}

/// Runs git as [`git`] does and returns what it answered, whether it failed or not, and whether
/// the input was written.
fn git_output(
    dir: &Path,
    index: Option<&TempIndex>,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<(std::process::Output, std::io::Result<()>), String> {
    use std::io::Write;
    if cancelled() {
        return Err("cancelled".into());
    }
    #[cfg(test)]
    GIT_CALLS.set(GIT_CALLS.get() + 1);
    let mut command = Command::new("git");
    command.current_dir(dir).args(args).envs(AUTHOR);
    if DETACHED.get() {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        // CREATE_NEW_PROCESS_GROUP
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0200);
    }
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", &index.0);
    }
    command
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run git: {error}"))?;
    // git answers while it reads: the input is written beside the reading of the output, or both
    // sides block once a pipe is full.
    let stdin = child.stdin.take();
    let (output, written) = std::thread::scope(|scope| {
        let writer = input.zip(stdin).map(|(bytes, mut stdin)| {
            // The pipe closes when the closure returns, which is what ends git's input.
            scope.spawn(move || stdin.write_all(bytes))
        });
        let output = child.wait_with_output();
        let written = writer.map_or(Ok(()), |writer| {
            writer
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        (output, written)
    });
    let output = output.map_err(|error| format!("could not run git: {error}"))?;
    Ok((output, written))
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// The path of `name` in the repository's git folder.
fn git_path(repo: &Path, name: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text(git(
        repo,
        None,
        &["rev-parse", "--git-path", name],
        None,
    )?));
    Ok(if path.is_absolute() {
        path
    } else {
        repo.join(path)
    })
}

/// The git folder every worktree of the repository shares, where the refs are.
fn common_folder(repo: &Path) -> Result<PathBuf, String> {
    let path = git(repo, None, &["rev-parse", "--git-common-dir"], None)?;
    // Relative to the folder git ran in; an absolute path stays itself.
    Ok(repo.join(text(path)))
}

/// The `\0`-ended fields of git's `-z` output.
fn fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
}

/// An entry of the repository's index.
struct Staged {
    /// `ls-files -v`'s tag: `H` for an entry git compares with the file as usual.
    tag: u8,
    mode: Vec<u8>,
    id: String,
}

/// The entries of the index under the pathspec (of an unmerged path, one of its stages).
fn staged(repo: &Path, pathspec: &str) -> Result<BTreeMap<Vec<u8>, Staged>, String> {
    let listing = git(
        repo,
        None,
        &["ls-files", "-z", "-s", "-v", "--", pathspec],
        None,
    )?;
    let mut entries = BTreeMap::new();
    for field in fields(&listing) {
        // `<tag> <mode> <id> <stage>\t<name>`
        let Some(tab) = field.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let mut parts = field[..tab].split(|byte| *byte == b' ');
        let tag = parts.next().and_then(|tag| tag.first().copied());
        let (Some(tag), Some(mode), Some(id)) = (tag, parts.next(), parts.next()) else {
            continue;
        };
        entries.insert(
            field[tab + 1..].to_vec(),
            Staged {
                tag,
                mode: mode.to_vec(),
                id: shown(id),
            },
        );
    }
    Ok(entries)
}

/// The files git stores with the bytes they have, so that a file it finds unchanged is the one
/// in the index: none when line endings are converted, else those no attribute converts.
fn unconverted<'a>(
    repo: &Path,
    pathspec: &str,
    index: &'a BTreeMap<Vec<u8>, Staged>,
) -> Result<HashSet<&'a [u8]>, String> {
    let autocrlf = git(repo, None, &["config", "--get", "core.autocrlf"], None)
        .map(text)
        .unwrap_or_default();
    if !matches!(
        autocrlf.to_ascii_lowercase().as_str(),
        "" | "false" | "no" | "off" | "0"
    ) {
        return Ok(HashSet::new());
    }
    let changed = git(
        repo,
        None,
        &["diff-files", "-z", "--name-only", "--", pathspec],
        None,
    )?;
    let changed: HashSet<&[u8]> = fields(&changed).collect();
    let mut clean: HashSet<&[u8]> = index
        .iter()
        .filter(|(name, entry)| entry.tag == b'H' && !changed.contains(name.as_slice()))
        .map(|(name, _)| name.as_slice())
        .collect();
    if clean.is_empty() {
        return Ok(clean);
    }
    let mut input = Vec::new();
    for name in &clean {
        input.extend_from_slice(name);
        input.push(0);
    }
    let said = git(
        repo,
        None,
        &[
            "check-attr",
            "-z",
            "--stdin",
            "text",
            "crlf",
            "eol",
            "filter",
            "ident",
            "working-tree-encoding",
        ],
        Some(&input),
    )?;
    // `<name>\0<attribute>\0<value>\0`, one after another.
    let said: Vec<&[u8]> = said.split(|byte| *byte == 0).collect();
    for answer in said.as_chunks::<3>().0 {
        if answer[2] != b"unspecified" && answer[2] != b"unset" {
            clean.remove(answer[0]);
        }
    }
    // A file checked out while conversion was on stays as it was written, and git still calls it
    // unchanged: its length is not the stored one then.
    let names: Vec<&[u8]> = clean.iter().copied().collect();
    let mut ids = String::new();
    for name in &names {
        ids.push_str(&index[*name].id);
        ids.push('\n');
    }
    let sizes = git(
        repo,
        None,
        &["cat-file", "--batch-check=%(objectsize)"],
        Some(ids.as_bytes()),
    )?;
    for (name, size) in names.iter().zip(text(sizes).lines()) {
        // An entry whose object is not a file's (a nested repository) is not compared.
        let differs = size.parse::<u64>().is_ok_and(|stored| {
            std::fs::symlink_metadata(repo.join(named(name)))
                .is_ok_and(|found| found.is_file() && found.len() != stored)
        });
        if differs {
            clean.remove(name);
        }
    }
    Ok(clean)
}

/// Stores `bytes` as they are and names them.
fn store(repo: &Path, bytes: &[u8]) -> Result<String, String> {
    git(
        repo,
        None,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        Some(bytes),
    )
    .map(text)
}

/// Reads and stores one file.
fn store_file(repo: &Path, name: &[u8]) -> Result<String, String> {
    let bytes = std::fs::read(repo.join(named(name)))
        .map_err(|error| format!("could not be read: {error}"))?;
    store(repo, &bytes)
}

/// What [`store_files`] made of each file: its id, or why it could not be stored.
type Stored = Vec<Result<String, String>>;

/// Stores the files `names` as they are, in the same order; an error when the checkpoint is
/// cancelled, or git cannot go on.
fn store_files(repo: &Path, names: &[&[u8]]) -> Result<Stored, String> {
    #[cfg(test)]
    if let Some(hook) = BEFORE_STORE.take() {
        hook();
    }
    // git reads one path a line, and takes a line that starts with a quote for a quoted path.
    let listable = |name: &[u8]| !name.starts_with(b"\"") && !name.contains(&b'\n');
    let listed: Vec<&[u8]> = names
        .iter()
        .copied()
        .filter(|name| listable(name))
        .collect();
    let mut listed = store_listed(repo, &listed)?.into_iter();
    let stored = names
        .iter()
        .map(|name| {
            listable(name)
                .then(|| listed.next())
                .flatten()
                .unwrap_or_else(|| store_file(repo, name))
        })
        .collect();
    if cancelled() {
        return Err("cancelled".into());
    }
    Ok(stored)
}

/// Stores files whose names git can read from a list, with one git command for all of them up to
/// each file it cannot store.
fn store_listed(repo: &Path, mut names: &[&[u8]]) -> Result<Stored, String> {
    let mut stored = Vec::with_capacity(names.len());
    while !names.is_empty() {
        let mut list = Vec::new();
        for name in names {
            list.extend_from_slice(name);
            list.push(b'\n');
        }
        let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
        let (output, _) = git_output(repo, None, &args, Some(&list))?;
        if signalled(output.status) {
            return Err(format!("git hash-object{ENDED_BY_SIGNAL}"));
        }
        // git answers in order, one id a line, and stops at the first file it cannot store.
        let answered = String::from_utf8_lossy(&output.stdout);
        let ids: Vec<&str> = answered
            .split_inclusive('\n')
            .filter_map(|line| line.strip_suffix('\n'))
            .map(str::trim)
            .collect();
        let done = ids.len().min(names.len());
        stored.extend(ids[..done].iter().map(|id| Ok((*id).to_string())));
        names = &names[done..];
        match names.split_first() {
            Some((failed, rest)) => {
                stored.push(store_file(repo, failed));
                names = rest;
            }
            None if !output.status.success() => {
                return Err(format!(
                    "git hash-object failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            None => {}
        }
    }
    Ok(stored)
}

/// The commit a nested repository is at, if `folder` is one with a commit.
fn nested_head(folder: &Path) -> Option<String> {
    if absent(&folder.join(".git")) {
        return None;
    }
    // git walks up past a `.git` it cannot use: then this folder is not a repository's top.
    let prefix = git(folder, None, &["rev-parse", "--show-prefix"], None).ok()?;
    if !text(prefix).is_empty() {
        return None;
    }
    git(folder, None, &["rev-parse", "-q", "--verify", "HEAD"], None)
        .ok()
        .map(text)
}

/// What [`files_tree`] made of the workspace.
struct FilesTree {
    tree: String,
    /// The files read for it, for the next checkpoint.
    seen: Cache,
    /// The files it does not hold, with the reason.
    unrecorded: Vec<(Vec<u8>, String)>,
    /// The links it holds that are links to a folder, which Windows makes differently.
    folder_links: HashSet<Vec<u8>>,
}

/// The session whose `/undo` wrote the file of this name beside another, if the name has
/// exactly that form.
fn beside_of(name: &str) -> Option<&str> {
    let (session, unique) = name.strip_prefix(BESIDE_PREFIX)?.rsplit_once('+')?;
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let parts: Vec<&str> = unique.split('-').collect();
    (!session.is_empty() && parts.len() == 3 && parts.into_iter().all(number)).then_some(session)
}

/// Whether the session holds its lock, in the git folder `common`.
fn live_session(common: &Path, session: &str) -> bool {
    Owner::held(&common.join(format!("{INDEX_COPY_PREFIX}{session}{OWNER_SUFFIX}")))
}

/// Whether the file was last written more than [`STALE_AFTER`] ago.
fn stale(found: &std::io::Result<std::fs::Metadata>) -> bool {
    found
        .as_ref()
        .ok()
        .and_then(|found| found.modified().ok())
        .and_then(|taken| taken.elapsed().ok())
        .is_some_and(|age| age > STALE_AFTER)
}

/// The tree of the workspace's files as they are now, byte for byte: what git tracks and what it
/// does not ignore. No line-ending conversion, filter or attribute touches what is stored.
fn files_tree(
    repo: &Path,
    common: &Path,
    pathspec: &str,
    cache: &Cache,
) -> Result<FilesTree, String> {
    let index = staged(repo, pathspec)?;
    let unconverted = unconverted(repo, pathspec, &index)?;
    let untracked = git(
        repo,
        None,
        &["ls-files", "-z", "-o", "--exclude-standard", "--", pathspec],
        None,
    )?;
    let names: BTreeSet<&[u8]> = index
        .keys()
        .map(Vec::as_slice)
        .chain(fields(&untracked))
        .collect();

    // `<mode> <id>\t<name>\0`, the form `update-index --index-info` reads.
    let mut entries = Vec::new();
    let mut entry = |mode: &[u8], id: &str, name: &[u8]| {
        entries.extend_from_slice(mode);
        entries.push(b' ');
        entries.extend_from_slice(id.as_bytes());
        entries.push(b'\t');
        entries.extend_from_slice(name);
        entries.push(0);
    };
    let mut seen = Cache::new();
    let mut unrecorded = Vec::new();
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut folder_links = HashSet::new();
    let mut to_read: Vec<(&[u8], &[u8], Seen)> = Vec::new();
    for name in names {
        // A nested repository git does not track is listed as a folder.
        let name = name.strip_suffix(b"/").unwrap_or(name);
        let path = repo.join(named(name));
        // What lies behind a link that took a folder's place is not the workspace's.
        if !reached_without_a_link(repo, &path) {
            continue;
        }
        let Ok(found) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let staged = index.get(name);
        // What a session killed while it wrote a file back left beside it.
        let left_over = path
            .file_name()
            .and_then(|file| file.to_str())
            .and_then(beside_of)
            .filter(|session| staged.is_none() && !live_session(common, session));
        if left_over.is_some() && stale(&Ok(found.clone())) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if found.is_dir() {
            let nested = staged.filter(|entry| entry.mode == NESTED_REPOSITORY);
            if let Some(id) = nested_head(&path).or_else(|| nested.map(|entry| entry.id.clone())) {
                entry(NESTED_REPOSITORY, &id, name);
            }
        } else if found.file_type().is_symlink() {
            #[cfg(windows)]
            if std::os::windows::fs::FileTypeExt::is_symlink_dir(&found.file_type()) {
                folder_links.insert(name.to_vec());
            }
            let target = std::fs::read_link(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            #[cfg(unix)]
            let bytes = std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()).to_vec();
            #[cfg(not(unix))]
            let bytes = target.to_string_lossy().replace('\\', "/").into_bytes();
            match store(repo, &bytes) {
                Ok(id) => entry(b"120000", &id, name),
                Err(error) => unrecorded.push((name.to_vec(), error)),
            }
        } else if found.is_file() {
            let now = Seen::of(&found);
            let mode = file_mode(&found, staged);
            if let Some(staged) = staged.filter(|_| unconverted.contains(name)) {
                entry(mode, &staged.id, name);
            } else if let Some((_, id)) = cache
                .get(name)
                .filter(|(then, _)| TRUSTS_CACHE && *then == now)
            {
                entry(mode, id, name);
                seen.insert(name.to_vec(), (now, id.clone()));
            } else if found.len() > LARGEST_COPIED {
                let reason = if staged.is_none() {
                    "untracked and larger than 100 MiB".to_string()
                } else {
                    format!(
                        "tracked and larger than 100 MiB; if it is unchanged, \
                         `git checkout -- ':/{}'` restores it",
                        shown(name).replace('\'', "'\\''")
                    )
                };
                unrecorded.push((name.to_vec(), reason));
            } else {
                to_read.push((name, mode, now));
            }
        }
    }
    let read: Vec<&[u8]> = to_read.iter().map(|(name, ..)| *name).collect();
    for ((name, mode, now), id) in to_read.iter().zip(store_files(repo, &read)?) {
        match id {
            Ok(id) => {
                entry(mode, &id, name);
                if !now.too_recent() {
                    seen.insert(name.to_vec(), (*now, id));
                }
            }
            Err(error) => unrecorded.push((name.to_vec(), error)),
        }
    }

    let tree = TempIndex::new(repo)?;
    git(
        repo,
        Some(&tree),
        &["update-index", "-z", "--index-info"],
        Some(&entries),
    )?;
    Ok(FilesTree {
        tree: text(git(repo, Some(&tree), &["write-tree"], None)?),
        seen,
        unrecorded,
        folder_links,
    })
}

/// The mode git records for a file.
fn file_mode(found: &std::fs::Metadata, staged: Option<&Staged>) -> &'static [u8] {
    #[cfg(unix)]
    let executable = {
        let _ = staged;
        std::os::unix::fs::PermissionsExt::mode(&found.permissions()) & 0o111 != 0
    };
    // No such bit in the file system: the index says.
    #[cfg(not(unix))]
    let executable = {
        let _ = found;
        staged.is_some_and(|entry| entry.mode == b"100755")
    };
    if executable {
        b"100755"
    } else {
        b"100644"
    }
}

/// The tree of the repository's index as it is now (read from a copy, so the index is not written).
fn index_tree(repo: &Path, index_file: &Path) -> Result<String, String> {
    let index = TempIndex::copy_of(repo, index_file)?;
    Ok(text(git(repo, Some(&index), &["write-tree"], None)?))
}

/// What `HEAD` names, in words: the branch (none when detached) and the commit (none before
/// the first one).
fn head(repo: &Path) -> String {
    let ask = |args: &[&str]| git(repo, None, args, None).ok().map(text);
    let commit = ask(&["rev-parse", "-q", "--verify", "HEAD"]);
    let commit = commit.as_deref().unwrap_or("no commit");
    match ask(&["symbolic-ref", "-q", "HEAD"]) {
        Some(branch) => format!("{branch} at {commit}"),
        None => format!("{commit} (detached)"),
    }
}

/// A checkpoint taken for a turn that has not started. Until [`Pending::start`], the session's
/// previous checkpoint is as it was: its ref, its copy of the index, and what the `write` and
/// `edit` calls of its turn created. Dropped without it, the pending one leaves nothing behind.
pub(crate) struct Pending {
    checkpoint: Checkpoint,
    commit: String,
    next_reference: String,
    next_index_copy: PathBuf,
    seen: Cache,
}

impl Pending {
    /// The files the checkpoint does not hold, each with the reason.
    pub(crate) fn unrecorded(&self) -> impl Iterator<Item = (String, &str)> {
        self.checkpoint.unrecorded()
    }

    /// The turn starts: this checkpoint takes the previous one's place, and the recorder starts
    /// afresh.
    pub(crate) fn start(mut self) -> Result<Checkpoint, String> {
        let checkpoint = self.checkpoint.clone();
        git(
            &checkpoint.repo,
            None,
            &["update-ref", &checkpoint.reference, &self.commit],
            None,
        )?;
        if checkpoint.had_index {
            std::fs::rename(&self.next_index_copy, &checkpoint.index_copy)
                .map_err(|error| format!("could not keep the copy of the git index: {error}"))?;
        } else {
            let _ = std::fs::remove_file(&checkpoint.index_copy);
        }
        *checkpoint.recorder.created() = Created::default();
        // Only now does a ref hold what the cache names.
        *checkpoint.recorder.cache() = std::mem::take(&mut self.seen);
        Ok(checkpoint)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = git(
            &self.checkpoint.repo,
            None,
            &["update-ref", "-d", &self.next_reference],
            None,
        );
        let _ = std::fs::remove_file(&self.next_index_copy);
    }
}

/// A checkpoint of a turn that starts at once.
#[cfg(test)]
pub(crate) fn capture(
    workspace: &Path,
    session: &str,
    recorder: &Recorder,
) -> Result<Option<Checkpoint>, String> {
    prepare(workspace, session, recorder, &CancellationToken::new())?
        .map(Pending::start)
        .transpose()
}

/// Takes a checkpoint of `workspace` for the ref `refs/ish/undo/<session>`. `Ok(None)` when the
/// workspace is not in a git repository (or git is not installed).
pub(crate) fn prepare(
    workspace: &Path,
    session: &str,
    recorder: &Recorder,
    cancel: &CancellationToken,
) -> Result<Option<Pending>, String> {
    // git gets no Ctrl-C of its own: the token is what stops the checkpoint, between commands.
    let _detached = Detached::new();
    let _cancellable = Cancellable::new(cancel);
    let Ok(top) = git(workspace, None, &["rev-parse", "--show-toplevel"], None) else {
        return Ok(None);
    };
    let repo = PathBuf::from(text(top));
    let prefix = text(git(workspace, None, &["rev-parse", "--show-prefix"], None)?);
    let index_file = git_path(&repo, "index")?;
    let index_copy = git_path(
        &repo,
        &format!("{INDEX_COPY_PREFIX}{session}{INDEX_COPY_SUFFIX}"),
    )?;
    let previous = recorder.cache().clone();
    let FilesTree {
        tree: files,
        seen,
        unrecorded,
        folder_links,
    } = files_tree(
        &repo,
        &common_folder(&repo)?,
        &format!(":(top,literal){prefix}"),
        &previous,
    )?;
    let common = common_folder(&repo)?;
    let owner = common.join(format!("{INDEX_COPY_PREFIX}{session}{OWNER_SUFFIX}"));
    {
        let mut held = recorder
            .owner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if held.as_ref().is_none_or(|held| held.path != owner) {
            *held = Owner::of(owner)?;
        }
    }
    let next_index_copy = git_path(
        &repo,
        &format!("{INDEX_COPY_PREFIX}{session}{NEXT_INDEX_SUFFIX}"),
    )?;
    let had_index = match std::fs::copy(&index_file, &next_index_copy) {
        Ok(_) => {
            // Some systems' copy keeps the source's time; the copy is as old as the checkpoint.
            date_now(&next_index_copy)?;
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&next_index_copy);
            false
        }
        Err(error) => return Err(format!("could not copy the git index: {error}")),
    };
    // The checkpoint commit has the index's tree as its parent, so what is staged stays
    // reachable too. An index with unmerged entries has no tree: what it names is reachable from
    // the commits being merged.
    let mut commit = vec!["commit-tree", &files, "-m", "ish undo checkpoint"];
    let staged = index_tree(&repo, &index_file)
        .and_then(|tree| {
            git(
                &repo,
                None,
                &["commit-tree", &tree, "-m", "ish undo checkpoint: index"],
                None,
            )
        })
        .map(text);
    if let Ok(parent) = &staged {
        commit.extend(["-p", parent]);
    }
    let files_commit = text(git(&repo, None, &commit, None)?);
    let reference = format!("{REF_PREFIX}{session}");
    let next_reference = format!("{reference}{NEXT_REF_SUFFIX}");
    git(
        &repo,
        None,
        &["update-ref", &next_reference, &files_commit],
        None,
    )?;
    prune_stale(&repo, &common, &reference, &index_copy);
    let head = head(&repo);
    Ok(Some(Pending {
        checkpoint: Checkpoint {
            repo,
            workspace: workspace.to_path_buf(),
            prefix,
            files,
            unrecorded,
            reference,
            index_file,
            index_copy,
            had_index,
            head,
            folder_links,
            recorder: recorder.clone(),
        },
        commit: files_commit,
        next_reference,
        next_index_copy,
        seen,
    }))
}

/// Deletes what sessions that are no longer there left behind more than [`STALE_AFTER`] ago:
/// checkpoint refs other than `keep`, and index copies other than `keep_copy`. The sessions'
/// locks are in `common`, since the refs are shared by every worktree.
fn prune_stale(repo: &Path, common: &Path, keep: &str, keep_copy: &Path) {
    let now = std::time::SystemTime::now();
    let Some(folder) = keep_copy.parent() else {
        return;
    };
    let live = |session: &str| {
        let session = session.strip_suffix(NEXT_REF_SUFFIX).unwrap_or(session);
        live_session(common, session)
    };
    // A temporary index is used for one command; an old one is a killed session's.
    for entry in std::fs::read_dir(folder.join(TEMP_FOLDER))
        .into_iter()
        .flatten()
        .flatten()
    {
        if stale(&entry.metadata()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if let Ok(listing) = git(
        repo,
        None,
        &[
            "for-each-ref",
            "--format=%(committerdate:unix) %(refname)",
            REF_PREFIX,
        ],
        None,
    ) {
        let now = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        for line in text(listing).lines() {
            let Some((taken, name)) = line.split_once(' ') else {
                continue;
            };
            let Ok(taken) = taken.parse::<u64>() else {
                continue;
            };
            if name != keep
                && now.saturating_sub(taken) > STALE_AFTER.as_secs()
                && !name.strip_prefix(REF_PREFIX).is_some_and(live)
            {
                let _ = git(repo, None, &["update-ref", "-d", name], None);
            }
        }
    }
    // The same folder outside a worktree.
    let mut entries: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    if folder != common {
        entries.extend(std::fs::read_dir(common).into_iter().flatten().flatten());
    }
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old = entry
            .metadata()
            .and_then(|found| found.modified())
            .is_ok_and(|taken| now.duration_since(taken).is_ok_and(|age| age > STALE_AFTER));
        let session = name.strip_prefix(INDEX_COPY_PREFIX).and_then(|rest| {
            rest.strip_suffix(INDEX_COPY_SUFFIX)
                .or_else(|| rest.strip_suffix(NEXT_INDEX_SUFFIX))
                .or_else(|| rest.strip_suffix(OWNER_SUFFIX))
        });
        if old && entry.path() != keep_copy && session.is_some_and(|session| !live(session)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// One path that differs between the checkpoint and now, as git names it (from the repository's
/// top, `/` between the parts).
struct Change {
    status: u8,
    old_mode: Vec<u8>,
    old_id: String,
    name: Vec<u8>,
}

/// The mode of a nested repository's entry in a tree.
const NESTED_REPOSITORY: &[u8] = b"160000";

/// The paths of the workspace that differ between the tree `then` and the tree `now`.
fn changes(checkpoint: &Checkpoint, now: &str) -> Result<Vec<Change>, String> {
    let raw = git(
        &checkpoint.repo,
        None,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--raw",
            &checkpoint.files,
            now,
            "--",
            &checkpoint.pathspec(),
        ],
        None,
    )?;
    let mut fields = raw.split(|byte| *byte == 0).filter(|f| !f.is_empty());
    let mut changes = Vec::new();
    while let (Some(entry), Some(name)) = (fields.next(), fields.next()) {
        // `:<old mode> <new mode> <old id> <new id> <status>`
        let mut parts = entry.split(|byte| *byte == b' ');
        let old_mode = parts.next().unwrap_or_default();
        let old_id = parts.nth(1).map(shown).unwrap_or_default();
        let status = parts.nth(1).and_then(|status| status.first().copied());
        let Some(status) = status else {
            return Err(format!(
                "git diff-tree printed an entry that could not be read: {}",
                String::from_utf8_lossy(entry)
            ));
        };
        changes.push(Change {
            status,
            old_mode: old_mode.strip_prefix(b":").unwrap_or(old_mode).to_vec(),
            old_id,
            name: name.to_vec(),
        });
    }
    Ok(changes)
}

/// The path git names with `name`.
fn named(name: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(name))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(name).into_owned())
    }
}

/// The name git gives the workspace path `relative`.
fn git_name(prefix: &str, relative: &Path) -> Vec<u8> {
    let mut name = prefix.as_bytes().to_vec();
    for (position, part) in relative.iter().enumerate() {
        if position > 0 {
            name.push(b'/');
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            name.extend_from_slice(part.as_bytes());
        }
        #[cfg(not(unix))]
        name.extend_from_slice(part.to_string_lossy().as_bytes());
    }
    name
}

fn shown(name: &[u8]) -> String {
    crate::agent::visible(&String::from_utf8_lossy(name))
}

/// Why the recorded file at `path` cannot be written back without removing something that is
/// not the turn's own, if so: a folder stands at the path, or a folder above it is no longer one.
fn blocked(path: &Path, top: &Path) -> Option<String> {
    if std::fs::symlink_metadata(path).is_ok_and(|found| found.is_dir()) {
        return Some(
            "a folder now stands where this file was; move it away and run /undo again".into(),
        );
    }
    let mut above = path.parent();
    while let Some(folder) = above {
        if folder == top || !folder.starts_with(top) {
            break;
        }
        if std::fs::symlink_metadata(folder).is_ok_and(|found| !found.is_dir()) {
            return Some(format!(
                "{} is no longer a folder; move it away and run /undo again",
                folder.display()
            ));
        }
        above = folder.parent();
    }
    None
}

/// Whether every folder between `workspace` and `path` is a real folder, not a link or a
/// junction: only then is what `path` names the workspace's own.
fn reached_without_a_link(workspace: &Path, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|folder| *folder != workspace && folder.starts_with(workspace))
        .all(|folder| std::fs::symlink_metadata(folder).is_ok_and(|found| found.is_dir()))
}

/// Puts the recorded bytes of one file back: written beside it and renamed over it, so the file
/// is never half written. A file that is there keeps its permissions.
fn write_back(
    repo: &Path,
    session: &str,
    change: &Change,
    folder_link: bool,
) -> Result<(), String> {
    // Only Windows has two kinds of link.
    #[cfg(not(windows))]
    let _ = folder_link;
    let path = repo.join(named(&change.name));
    let bytes = git(repo, None, &["cat-file", "blob", &change.old_id], None)?;
    let failed = |error: std::io::Error| format!("could not be written: {error}");
    let Some(folder) = path.parent() else {
        return Err("could not be written: it has no folder".into());
    };
    std::fs::create_dir_all(folder).map_err(failed)?;
    let there = std::fs::symlink_metadata(&path).ok();
    #[cfg(unix)]
    if change.old_mode == b"120000" {
        if there.is_some() {
            std::fs::remove_file(&path).map_err(failed)?;
        }
        let target = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&bytes);
        return std::os::unix::fs::symlink(target, &path).map_err(failed);
    }
    #[cfg(windows)]
    if change.old_mode == b"120000" {
        use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
        if let Some(there) = &there {
            // A link to a folder is removed as a folder is.
            if there.file_type().is_symlink_dir() {
                std::fs::remove_dir(&path).map_err(failed)?;
            } else {
                std::fs::remove_file(&path).map_err(failed)?;
            }
        }
        let target = String::from_utf8_lossy(&bytes).replace('/', "\\");
        return if folder_link {
            symlink_dir(target, &path)
        } else {
            symlink_file(target, &path)
        }
        .map_err(failed);
    }
    let beside = folder.join(format!("{BESIDE_PREFIX}{session}+{}", unique()));
    let written = std::fs::write(&beside, &bytes).and_then(|()| {
        if let Some(there) = there.as_ref().filter(|there| there.is_file()) {
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut permissions = there.permissions();
            #[cfg(windows)]
            // Windows only, where clearing the flag opens the file to no one else.
            #[allow(clippy::permissions_set_readonly_false)]
            if permissions.readonly() {
                // Windows does not replace a read-only file.
                permissions.set_readonly(false);
                std::fs::set_permissions(&path, permissions.clone())?;
                permissions.set_readonly(true);
            }
            std::fs::set_permissions(&beside, permissions.clone())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&beside)?.permissions();
            let mode = permissions.mode();
            permissions.set_mode(if change.old_mode == b"100755" {
                mode | ((mode & 0o444) >> 2)
            } else {
                mode & !0o111
            });
            std::fs::set_permissions(&beside, permissions)?;
        }
        std::fs::rename(&beside, &path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written.map_err(failed)
}

/// What became of the index file.
enum Index {
    /// It already is as it was.
    Unchanged,
    Restored,
    /// The checkpoint's copy of it is no longer there, so nothing can put it back.
    CopyGone,
}

/// Puts the index file back as the checkpoint's copy has it, under git's own index lock.
fn restore_index(checkpoint: &Checkpoint) -> Result<Index, String> {
    let read = |path: &Path| match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    };
    let then = if checkpoint.had_index {
        match read(&checkpoint.index_copy)? {
            Some(copy) => Some(copy),
            None => return Ok(Index::CopyGone),
        }
    } else {
        None
    };
    if read(&checkpoint.index_file)? == then {
        return Ok(Index::Unchanged);
    }
    replace_under_lock(&checkpoint.index_file, then.as_deref(), || {})?;
    Ok(Index::Restored)
}

/// Writes `contents` to the index file at `index` (`None`: removes it) under git's index lock.
/// `released` runs once the lock is no longer this call's.
fn replace_under_lock(
    index: &Path,
    contents: Option<&[u8]>,
    released: impl FnOnce(),
) -> Result<(), String> {
    use std::io::Write;
    let mut lock = index.to_path_buf().into_os_string();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "another git command holds {}; run /undo again when it has ended",
                    lock.display()
                )
            } else {
                format!("could not create {}: {error}", lock.display())
            }
        })?;
    let written = match contents {
        Some(bytes) => file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                std::fs::rename(&lock, index)
            }),
        None => {
            drop(file);
            let removed = std::fs::remove_file(index);
            if removed.is_ok() {
                let _ = std::fs::remove_file(&lock);
            }
            removed
        }
    };
    // After a failure the lock is still this call's. After the rename it is gone, and a lock at
    // that path is another command's.
    if written.is_err() {
        let _ = std::fs::remove_file(&lock);
    }
    released();
    written.map_err(|error| format!("could not be written: {error}"))
}

/// Puts back what `checkpoint` recorded and says what it did. `Err`: nothing was changed. When
/// the report is [complete](Report::complete) the checkpoint is used up and deleted; otherwise
/// it is kept, and `restore` can be called again.
pub(crate) fn restore(checkpoint: &Checkpoint) -> Result<Report, String> {
    // A Ctrl-C during `/undo` does not end a command half-way through it.
    let _detached = Detached::new();
    let repo = &checkpoint.repo;
    let cache = checkpoint.recorder.cache().clone();
    let now = files_tree(repo, &common_folder(repo)?, &checkpoint.pathspec(), &cache)?.tree;
    let changes = changes(checkpoint, &now)?;
    let (created_files, created_folders) = {
        let created = checkpoint.recorder.created();
        (created.files.clone(), created.folders.clone())
    };
    // A created file that the checkpoint recorded (it was deleted and written again during the
    // turn) is restored, not deleted.
    let recorded: HashSet<Vec<u8>> = if created_files.is_empty() {
        HashSet::new()
    } else {
        git(
            repo,
            None,
            &["ls-tree", "-r", "-z", "--name-only", &checkpoint.files],
            None,
        )?
        .split(|byte| *byte == 0)
        .map(<[u8]>::to_vec)
        .collect()
    };

    let mut report = Report::default();
    let mut settled = HashSet::new();
    for (name, reason) in &checkpoint.unrecorded {
        report
            .skipped
            .push((shown(name), format!("not in the checkpoint: {reason}")));
        settled.insert(name.clone());
    }
    for (relative, as_left) in &created_files {
        let name = git_name(&checkpoint.prefix, relative);
        if recorded.contains(&name) {
            continue;
        }
        let path = checkpoint.workspace.join(relative);
        if !reached_without_a_link(&checkpoint.workspace, &path) {
            // Deleting it would delete a file of wherever the link leads.
            if !absent(&path) {
                report.left.push(shown(&name));
                settled.insert(name);
            }
            continue;
        }
        // Only the file the turn left is deleted: what stands there now in its place is not the
        // call's.
        let Some(now) = stamp(&path) else {
            continue;
        };
        if *as_left != Some(now) {
            report.left.push(shown(&name));
            settled.insert(name);
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => report.removed.push(shown(&name)),
            Err(error) => report
                .failed
                .push((shown(&name), format!("could not be removed: {error}"))),
        }
        settled.insert(name);
    }

    for change in &changes {
        if settled.contains(&change.name) {
            continue;
        }
        if change.status == b'A' {
            report.left.push(shown(&change.name));
        } else if change.old_mode == NESTED_REPOSITORY {
            report.skipped.push((
                shown(&change.name),
                "a nested repository: its files and commits are not recorded".into(),
            ));
        } else if let Some(reason) = blocked(&repo.join(named(&change.name)), repo) {
            report.failed.push((shown(&change.name), reason));
        } else {
            let session = checkpoint.reference.strip_prefix(REF_PREFIX);
            let folder_link = checkpoint.folder_links.contains(&change.name);
            match write_back(repo, session.unwrap_or_default(), change, folder_link) {
                Ok(()) => report.restored.push(shown(&change.name)),
                Err(error) => report.failed.push((shown(&change.name), error)),
            }
        }
    }

    // The folders the turn's calls created, deepest first, when nothing is left in them.
    for relative in created_folders.iter().rev() {
        let path = checkpoint.workspace.join(relative);
        // `remove_dir` removes a junction itself, so the folder is looked at as well.
        if reached_without_a_link(&checkpoint.workspace, &path)
            && std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir())
            && std::fs::remove_dir(&path).is_ok()
        {
            let mut name = shown(&git_name(&checkpoint.prefix, relative));
            name.push('/');
            report.removed.push(name);
        }
    }

    // Files and the index go back; commits, branches and stashes are the user's history and stay.
    let now = head(repo);
    if now != checkpoint.head {
        report.skipped.push((
            "HEAD".into(),
            format!(
                "it moved from {} to {now} during the turn: commits and branch changes are not undone",
                checkpoint.head
            ),
        ));
    }
    match restore_index(checkpoint) {
        Ok(Index::Unchanged) => {}
        Ok(Index::Restored) => report.index_restored = true,
        Ok(Index::CopyGone) => report.skipped.push((
            "the git index".into(),
            format!(
                "the checkpoint's copy {} is gone, so the index is left as it is",
                checkpoint.index_copy.display()
            ),
        )),
        Err(error) => report.failed.push(("the git index".into(), error)),
    }
    if report.complete() {
        discard(checkpoint);
    }
    Ok(report)
}

/// Deletes the checkpoint: its ref and its copy of the index (the session ends, or there is no
/// newer checkpoint to replace it).
pub(crate) fn discard(checkpoint: &Checkpoint) {
    let _ = git(
        &checkpoint.repo,
        None,
        &["update-ref", "-d", &checkpoint.reference],
        None,
    );
    let _ = std::fs::remove_file(&checkpoint.index_copy);
    // What it recorded may be pruned by git from now on.
    checkpoint.recorder.cache().clear();
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Repo(pub(crate) PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// A repository with a commit, then a staged change, a partly staged change, an unstaged
    /// change and an untracked file, plus one stash entry of the user's.
    pub(crate) fn repo() -> Repo {
        let root = std::env::temp_dir().join(format!("ish-undo-{}", unique()));
        std::fs::create_dir_all(&root).unwrap();
        let repo = Repo(root.canonicalize().unwrap());
        let root = &repo.0;
        run(root, &["init", "-q"]);
        run(root, &["config", "core.autocrlf", "false"]);
        for name in ["staged.txt", "partly.txt", "unstaged.txt", "stashed.txt"] {
            std::fs::write(root.join(name), "committed\n").unwrap();
        }
        run(root, &["add", "-A"]);
        run(root, &["commit", "-qm", "initial"]);
        std::fs::write(root.join("stashed.txt"), "user's stash\n").unwrap();
        run(root, &["stash", "push", "-q", "-m", "the user's own stash"]);
        std::fs::write(root.join("staged.txt"), "staged\n").unwrap();
        run(root, &["add", "staged.txt"]);
        std::fs::write(root.join("partly.txt"), "first\n").unwrap();
        run(root, &["add", "partly.txt"]);
        std::fs::write(root.join("partly.txt"), "first\nsecond\n").unwrap();
        std::fs::write(root.join("unstaged.txt"), "unstaged\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
        repo
    }

    /// What the user sees of a repository: status, stash list, staged diff, unstaged diff and
    /// the untracked file's text.
    pub(crate) fn state(root: &Path) -> Vec<String> {
        vec![
            run(root, &["status", "--porcelain"]),
            run(root, &["stash", "list"]),
            run(root, &["diff", "--cached"]),
            run(root, &["diff"]),
            std::fs::read_to_string(root.join("untracked.txt")).unwrap_or_default(),
        ]
    }

    /// What a checkpoint must not touch at all: the modification time of every file of the
    /// working tree, and the bytes of the index file.
    pub(crate) fn untouched(root: &Path) -> (Vec<(String, std::time::SystemTime)>, Vec<u8>) {
        let mut times: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        times.sort();
        (times, std::fs::read(root.join(".git/index")).unwrap())
    }

    fn checkpoint(root: &Path) -> (Checkpoint, Recorder) {
        let recorder = Recorder::default();
        let checkpoint = capture(root, "test", &recorder)
            .unwrap()
            .expect("a git workspace");
        (checkpoint, recorder)
    }

    /// What a `write` call does: the file and the folders above it, under the recorder's watch.
    fn write_call(recorder: &Recorder, root: &Path, relative: &str, text: &str) {
        let _watch = recorder.watch(root, Path::new(relative));
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn refs(root: &Path) -> String {
        run(root, &["for-each-ref", "--format=%(refname)", "refs/ish/"])
    }

    fn index_copies(root: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(root.join(".git"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(INDEX_COPY_PREFIX) && name.ends_with(INDEX_COPY_SUFFIX))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_checkpoint_changes_nothing_the_user_sees() {
        let repo = repo();
        // `git status` refreshes the index, so it runs before the index is read.
        let before = state(&repo.0);
        let kept = untouched(&repo.0);
        assert_eq!(kept.0.len(), 5, "{:?}", kept.0);
        let (checkpoint, _) = checkpoint(&repo.0);
        assert_eq!(untouched(&repo.0), kept);
        assert_eq!(state(&repo.0), before);
        // Only the private ref and the copy of the index in the git folder are added.
        assert_eq!(refs(&repo.0).trim(), "refs/ish/undo/test");
        assert_eq!(index_copies(&repo.0), ["ish-undo-test.index"]);
        discard(&checkpoint);
        assert!(refs(&repo.0).is_empty());
        assert!(index_copies(&repo.0).is_empty());
    }

    #[test]
    fn undo_restores_exactly_the_files_and_index_the_checkpoint_recorded() {
        let repo = repo();
        let root = &repo.0;
        let before = state(root);
        let index = std::fs::read(root.join(".git/index")).unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        let (checkpoint, recorder) = checkpoint(root);
        // The turn edits, deletes, adds (in a new folder and in one that was there), and stages.
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "agent\n").unwrap();
        std::fs::remove_file(root.join("staged.txt")).unwrap();
        write_call(&recorder, root, "new/dir/file.txt", "agent\n");
        write_call(&recorder, root, "empty/file.txt", "agent\n");
        run(root, &["add", "-A"]);
        let report = restore(&checkpoint).unwrap();
        assert!(report.complete(), "{report:?}");
        // The index file is the one the checkpoint copied, byte for byte; read before `git
        // status`, which may write it again.
        assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(state(root), before);
        // The folders the calls created are gone; the folder that was there stays.
        assert!(!root.join("new").exists());
        assert!(root.join("empty").is_dir());
        assert!(!root.join("empty/file.txt").exists());
        let mut removed = report.removed.clone();
        removed.sort();
        assert_eq!(
            removed,
            ["empty/file.txt", "new/", "new/dir/", "new/dir/file.txt"]
        );
        let mut restored = report.restored.clone();
        restored.sort();
        assert_eq!(restored, ["staged.txt", "unstaged.txt", "untracked.txt"]);
        assert!(report.index_restored);
        assert!(report.left.is_empty() && report.failed.is_empty());
        // A complete undo uses the checkpoint up.
        assert!(refs(root).is_empty());
        assert!(index_copies(root).is_empty());
    }

    // `/undo` deletes only what it saw a `write` or `edit` call create: a file that was there
    // before the turn but that the checkpoint could not record is never taken for a new one.

    #[test]
    fn undo_keeps_a_file_git_ignored_until_the_turn_rewrote_the_ignore_file() {
        let repo = repo();
        let root = &repo.0;
        std::fs::write(root.join(".gitignore"), "private.cfg\n").unwrap();
        std::fs::write(root.join("private.cfg"), "the user's\n").unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::write(root.join(".gitignore"), "").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("private.cfg")).unwrap(),
            "the user's\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".gitignore")).unwrap(),
            "private.cfg\n"
        );
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(report.left, ["private.cfg"]);
    }

    #[test]
    fn undo_keeps_an_ignored_file_the_turn_moved_and_a_file_a_command_made() {
        let repo = repo();
        let root = &repo.0;
        std::fs::write(root.join(".gitignore"), "cache/\n").unwrap();
        std::fs::create_dir(root.join("cache")).unwrap();
        std::fs::write(root.join("cache/only-copy.bin"), "the only copy\n").unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::rename(root.join("cache/only-copy.bin"), root.join("moved.bin")).unwrap();
        // A command of the turn creates a file: the session did not see a call create it.
        std::fs::write(root.join("by-command.txt"), "made by a command\n").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("moved.bin")).unwrap(),
            "the only copy\n"
        );
        assert!(root.join("by-command.txt").exists());
        assert!(report.removed.is_empty(), "{report:?}");
        let mut left = report.left.clone();
        left.sort();
        assert_eq!(left, ["by-command.txt", "moved.bin"]);
        let text = report.text();
        assert!(text.contains("Left in place 2"), "{text}");
    }

    #[test]
    fn undo_keeps_the_files_of_a_nested_repository_whose_git_folder_the_turn_removed() {
        let repo = repo();
        let root = &repo.0;
        let nested = root.join("vendor/lib");
        std::fs::create_dir_all(&nested).unwrap();
        run(&nested, &["init", "-q"]);
        std::fs::write(nested.join("lib.txt"), "nested, committed\n").unwrap();
        run(&nested, &["add", "-A"]);
        run(&nested, &["commit", "-qm", "nested"]);
        std::fs::write(nested.join("notes.txt"), "nested, not committed\n").unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::remove_dir_all(nested.join(".git")).unwrap();
        let report = restore(&taken).unwrap();
        assert_eq!(
            std::fs::read_to_string(nested.join("lib.txt")).unwrap(),
            "nested, committed\n"
        );
        assert_eq!(
            std::fs::read_to_string(nested.join("notes.txt")).unwrap(),
            "nested, not committed\n"
        );
        assert!(report.removed.is_empty(), "{report:?}");
        // It says that the nested repository is not restored, and why.
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].0, "vendor/lib");
    }

    #[test]
    fn a_recorder_notes_only_what_a_call_created_inside_the_workspace() {
        let repo = repo();
        let root = &repo.0;
        std::fs::create_dir(root.join("there")).unwrap();
        let recorder = Recorder::default();
        // A file that exists is not created by the call that rewrites it.
        write_call(&recorder, root, "unstaged.txt", "agent\n");
        // A call that fails creates nothing.
        drop(recorder.watch(root, Path::new("never-written.txt")));
        // A path that leaves the workspace, or is the workspace, is never noted.
        drop(recorder.watch(root, Path::new("../outside.txt")));
        drop(recorder.watch(root, Path::new("")));
        write_call(&recorder, root, "there/a/b.txt", "agent\n");
        let created = recorder.created();
        assert_eq!(
            created.files.keys().collect::<Vec<_>>(),
            [Path::new("there/a/b.txt")]
        );
        assert_eq!(
            created.folders.iter().collect::<Vec<_>>(),
            [Path::new("there/a")]
        );
    }

    #[test]
    fn a_created_file_that_the_checkpoint_recorded_is_restored_not_deleted() {
        let repo = repo();
        let root = &repo.0;
        let (taken, recorder) = checkpoint(root);
        // A command deletes a file of the user's, then a call writes it again.
        std::fs::remove_file(root.join("untracked.txt")).unwrap();
        write_call(&recorder, root, "untracked.txt", "agent\n");
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert_eq!(report.restored, ["untracked.txt"]);
        assert!(report.removed.is_empty());
    }

    /// A second checkpoint of the session replaces the first under the same ref, and what it
    /// recorded outlives a `git gc` that prunes everything unreachable.
    #[test]
    fn the_latest_checkpoint_of_a_session_keeps_its_ref() {
        let repo = repo();
        let root = &repo.0;
        let recorder = Recorder::default();
        capture(root, "test", &recorder).unwrap().unwrap();
        std::fs::write(root.join("unstaged.txt"), "second prompt\n").unwrap();
        let second = capture(root, "test", &recorder).unwrap().unwrap();
        assert_eq!(refs(root).trim(), "refs/ish/undo/test");
        run(root, &["gc", "-q", "--prune=now"]);
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        let report = restore(&second).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("unstaged.txt")).unwrap(),
            "second prompt\n"
        );
    }

    #[test]
    fn an_undo_that_stops_part_way_says_what_it_did_and_can_be_run_again() {
        let repo = repo();
        let root = &repo.0;
        let before = state(root);
        let (taken, recorder) = checkpoint(root);
        // The turn edits one file, and puts a folder with a file where another file was.
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        std::fs::remove_file(root.join("partly.txt")).unwrap();
        std::fs::create_dir(root.join("partly.txt")).unwrap();
        std::fs::write(root.join("partly.txt/kept.txt"), "made by a command\n").unwrap();
        write_call(&recorder, root, "new.txt", "agent\n");
        let report = restore(&taken).unwrap();
        assert!(!report.complete());
        assert_eq!(report.restored, ["unstaged.txt"]);
        assert_eq!(report.removed, ["new.txt"]);
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].0, "partly.txt");
        assert!(report.failed[0].1.contains("a folder now stands"));
        assert_eq!(report.left, ["partly.txt/kept.txt"]);
        // Nothing under the folder was removed, and the checkpoint is kept.
        assert!(root.join("partly.txt/kept.txt").exists());
        assert_eq!(refs(root).trim(), "refs/ish/undo/test");
        let text = report.text();
        assert!(text.contains("Restored 1: unstaged.txt"), "{text}");
        assert!(
            text.contains("Could not be restored:\n  partly.txt: "),
            "{text}"
        );

        // The folder is moved away: the same checkpoint restores the rest.
        std::fs::rename(root.join("partly.txt"), root.join("moved-away")).unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.restored, ["partly.txt"]);
        std::fs::remove_dir_all(root.join("moved-away")).unwrap();
        assert_eq!(state(root), before);
        assert!(refs(root).is_empty());
    }

    #[test]
    fn an_index_another_git_command_holds_is_reported_and_restored_on_the_next_undo() {
        let repo = repo();
        let root = &repo.0;
        let before = state(root);
        let (taken, _) = checkpoint(root);
        run(root, &["add", "-A"]);
        std::fs::write(root.join(".git/index.lock"), "").unwrap();
        let report = restore(&taken).unwrap();
        assert!(!report.complete());
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].0, "the git index");
        // The lock of the other command is not touched.
        assert!(root.join(".git/index.lock").exists());
        std::fs::remove_file(root.join(".git/index.lock")).unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete() && report.index_restored, "{report:?}");
        assert_eq!(state(root), before);
    }

    #[test]
    fn undo_says_that_a_commit_the_turn_made_is_not_undone() {
        let repo = repo();
        let root = &repo.0;
        let (taken, _) = checkpoint(root);
        let before = run(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        run(root, &["commit", "-qam", "made by the turn"]);
        let after = run(root, &["rev-parse", "HEAD"]);
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        // The files are back; the commit stays, and the report says so.
        assert_eq!(
            std::fs::read_to_string(root.join("unstaged.txt")).unwrap(),
            "unstaged\n"
        );
        assert_eq!(run(root, &["rev-parse", "HEAD"]), after);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].0, "HEAD");
        assert!(report.skipped[0].1.contains(before.trim()), "{report:?}");
        assert!(report.skipped[0].1.contains(after.trim()), "{report:?}");
        assert!(report.text().contains("Not restored by /undo:\n  HEAD: "));
    }

    #[test]
    fn undo_says_that_a_branch_change_at_the_same_commit_is_not_undone() {
        let repo = repo();
        let root = &repo.0;
        let (taken, _) = checkpoint(root);
        let was = run(root, &["symbolic-ref", "HEAD"]);
        run(root, &["checkout", "-q", "-b", "made-by-the-turn"]);
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].0, "HEAD");
        assert!(report.skipped[0].1.contains(was.trim()), "{report:?}");
        assert!(
            report.skipped[0].1.contains("refs/heads/made-by-the-turn"),
            "{report:?}"
        );
    }

    /// The index goes back as it was, with the flags a tree does not hold: a file outside a
    /// sparse checkout stays outside it.
    #[test]
    fn undo_keeps_the_files_a_sparse_checkout_leaves_out() {
        let repo = repo();
        let root = &repo.0;
        run(root, &["add", "-A"]);
        run(root, &["commit", "-qm", "all"]);
        run(
            root,
            &["sparse-checkout", "set", "--no-cone", "/*", "!/partly.txt"],
        );
        assert!(!root.join("partly.txt").exists());
        let entries = || run(root, &["ls-files", "-t"]);
        let before = (entries(), run(root, &["status", "--porcelain"]));
        assert!(before.0.contains("S partly.txt"), "{}", before.0);
        let (taken, _) = checkpoint(root);
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        run(root, &["add", "unstaged.txt"]);
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!((entries(), run(root, &["status", "--porcelain"])), before);
        assert!(!root.join("partly.txt").exists());
    }

    /// A link to the folder `target`: a symbolic link, on Windows a junction (which needs no
    /// privilege).
    fn link_folder(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let output = Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(output.status.success(), "mklink /J: {output:?}");
        }
    }

    /// A folder the turn replaced by a link is not deleted through: neither a file the turn
    /// created below it, nor a folder it created, nor the link.
    #[test]
    fn undo_deletes_nothing_through_a_folder_that_became_a_link() {
        let repo = repo();
        let root = &repo.0;
        let outside = Repo(std::env::temp_dir().join(format!("ish-undo-outside-{}", unique())));
        std::fs::create_dir_all(outside.0.join("sub")).unwrap();
        std::fs::write(outside.0.join("out.txt"), "the user's\n").unwrap();
        let (taken, recorder) = checkpoint(root);
        write_call(&recorder, root, "build/out.txt", "agent\n");
        write_call(&recorder, root, "keep/sub/made.txt", "agent\n");
        std::fs::remove_dir_all(root.join("build")).unwrap();
        link_folder(&outside.0, &root.join("build"));
        std::fs::remove_dir_all(root.join("keep/sub")).unwrap();
        link_folder(&outside.0.join("sub"), &root.join("keep/sub"));
        let report = restore(&taken).unwrap();
        assert!(outside.0.join("out.txt").exists(), "{report:?}");
        assert!(outside.0.join("sub").is_dir(), "{report:?}");
        assert!(
            !report.removed.iter().any(|name| name == "build/out.txt"),
            "{report:?}"
        );
        for link in ["build", "keep/sub"] {
            assert!(
                std::fs::symlink_metadata(root.join(link)).is_ok(),
                "{link}: {report:?}"
            );
        }
        assert!(
            report.left.iter().any(|name| name == "build/out.txt"),
            "{report:?}"
        );
    }

    /// A file that took the place of one the turn created is not the turn's: it stays, also when
    /// a later call of the turn rewrote it. A file the turn's own calls wrote twice is theirs.
    #[test]
    fn undo_keeps_a_file_that_replaced_one_the_turn_created() {
        let repo = repo();
        let root = &repo.0;
        std::fs::write(root.join(".gitignore"), "keep/\nignored.md\n").unwrap();
        std::fs::create_dir(root.join("keep")).unwrap();
        for name in ["notes.md", "other.md", "ignored.md"] {
            std::fs::write(root.join("keep").join(name), "the user's only copy\n").unwrap();
        }
        let (taken, recorder) = checkpoint(root);
        for name in ["notes.md", "other.md", "ignored.md", "twice.md"] {
            write_call(&recorder, root, name, "agent\n");
        }
        write_call(&recorder, root, "twice.md", "agent, again and longer\n");
        for name in ["notes.md", "other.md", "ignored.md"] {
            std::fs::rename(root.join("keep").join(name), root.join(name)).unwrap();
        }
        write_call(
            &recorder,
            root,
            "other.md",
            "the user's only copy, edited\n",
        );
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        for name in ["notes.md", "other.md", "ignored.md"] {
            assert!(root.join(name).exists(), "{name}: {report:?}");
        }
        assert!(!root.join("twice.md").exists(), "{report:?}");
        assert_eq!(report.removed, ["twice.md"]);
        let mut left = report.left.clone();
        left.sort();
        assert_eq!(left, ["ignored.md", "notes.md", "other.md"]);
    }

    /// Once the new index is in place the lock is no longer ours: a git command that takes it
    /// then keeps it.
    #[test]
    fn a_lock_another_command_takes_after_the_index_is_written_stays() {
        let repo = repo();
        let index = repo.0.join(".git/index");
        let lock = repo.0.join(".git/index.lock");
        let bytes = std::fs::read(&index).unwrap();
        replace_under_lock(&index, Some(&bytes), || {
            std::fs::write(&lock, "another command's").unwrap();
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "another command's");
    }

    fn age(path: &Path, by: std::time::Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - by)
            .unwrap();
    }

    /// The copy of the index is as old as the checkpoint, whatever the index file's own time is
    /// (some systems' copy keeps it), so no other session takes it for a leftover.
    #[test]
    fn the_copy_of_an_old_index_is_new() {
        let repo = repo();
        age(&repo.0.join(".git/index"), STALE_AFTER + STALE_AFTER);
        let (_taken, _) = checkpoint(&repo.0);
        let copy = repo.0.join(".git/ish-undo-test.index");
        let copied = std::fs::metadata(copy).unwrap().modified().unwrap();
        let since = std::time::SystemTime::now()
            .duration_since(copied)
            .unwrap_or_default();
        assert!(since < std::time::Duration::from_secs(3600), "{since:?}");
    }

    #[test]
    fn an_undo_whose_index_copy_is_gone_is_complete_and_says_so() {
        let repo = repo();
        let root = &repo.0;
        let (taken, _) = checkpoint(root);
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        run(root, &["add", "unstaged.txt"]);
        std::fs::remove_file(root.join(".git/ish-undo-test.index")).unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.restored, ["unstaged.txt"]);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].0, "the git index");
        assert!(!report.index_restored);
    }

    /// A session that is still there, however long idle, keeps its checkpoint.
    #[test]
    fn another_session_prunes_only_what_no_live_session_holds() {
        let repo = repo();
        let root = &repo.0;
        let live = Recorder::default();
        capture(root, "idle", &live).unwrap().unwrap();
        // Eight days later: the ref's commit and the copy are both old.
        let tree = run(root, &["rev-parse", "refs/ish/undo/idle^{tree}"]);
        let old = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - STALE_AFTER.as_secs()
            - 3600;
        let commit = Command::new("git")
            .current_dir(root)
            .envs(AUTHOR)
            .env("GIT_COMMITTER_DATE", format!("{old} +0000"))
            .args(["commit-tree", tree.trim(), "-m", "old"])
            .output()
            .unwrap();
        let commit = String::from_utf8(commit.stdout).unwrap();
        run(root, &["update-ref", "refs/ish/undo/idle", commit.trim()]);
        age(
            &root.join(".git/ish-undo-idle.index"),
            STALE_AFTER + STALE_AFTER,
        );
        let other = Recorder::default();
        capture(root, "other", &other).unwrap().unwrap();
        assert!(refs(root).contains("refs/ish/undo/idle"));
        assert!(root.join(".git/ish-undo-idle.index").exists());
        // The session ends without deleting anything, as a killed one does.
        drop(live);
        capture(root, "other", &other).unwrap().unwrap();
        assert!(!refs(root).contains("refs/ish/undo/idle"), "{}", refs(root));
        assert!(!root.join(".git/ish-undo-idle.index").exists());
        assert!(!root.join(".git/ish-undo-idle.owner").exists());
    }

    /// The workspace's folder name is a name, not a pattern: `w[1]` is not `w1`.
    #[test]
    fn undo_changes_nothing_outside_a_workspace_whose_name_reads_as_a_pattern() {
        let repo = repo();
        let root = &repo.0;
        for folder in ["w[1]", "w1"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("file.txt"), "before\n").unwrap();
        }
        let recorder = Recorder::default();
        let taken = capture(&root.join("w[1]"), "test", &recorder)
            .unwrap()
            .unwrap();
        for folder in ["w[1]", "w1"] {
            std::fs::write(root.join(folder).join("file.txt"), "after\n").unwrap();
        }
        let report = restore(&taken).unwrap();
        assert_eq!(report.restored, ["w[1]/file.txt"], "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("w1/file.txt")).unwrap(),
            "after\n"
        );
    }

    /// A temporary index names every file of the workspace: it is not put where others look.
    #[test]
    fn the_temporary_index_is_kept_in_the_git_folder_for_its_owner_alone() {
        let repo = repo();
        let index = TempIndex::new(&repo.0).unwrap();
        let folder = index.0.parent().unwrap();
        assert!(
            folder.starts_with(repo.0.join(".git")),
            "{}",
            folder.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
    }

    /// Undo puts back bytes, whatever the user's git settings and attributes would convert.
    #[test]
    fn undo_is_byte_exact_with_line_ending_conversion_configured() {
        let repo = repo();
        let root = &repo.0;
        let files: [(&str, &[u8]); 5] = [
            ("lf.txt", b"one\ntwo\n"),
            ("crlf.txt", b"one\r\ntwo\r\n"),
            ("mixed.txt", b"one\r\ntwo\n"),
            ("rule.dat", b"attribute says crlf\nkept as lf\n"),
            ("untracked-lf.txt", b"new\n"),
        ];
        run(root, &["config", "core.autocrlf", "true"]);
        std::fs::write(root.join(".gitattributes"), "*.dat text eol=crlf\n").unwrap();
        for (name, bytes) in files {
            std::fs::write(root.join(name), bytes).unwrap();
            if name != "untracked-lf.txt" {
                run(root, &["add", name, ".gitattributes"]);
            }
        }
        run(root, &["commit", "-qm", "line endings"]);
        let (taken, _) = checkpoint(root);
        for (name, _) in files {
            std::fs::write(root.join(name), "changed by the turn\n").unwrap();
        }
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        for (name, bytes) in files {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), bytes, "{name}");
        }
    }

    /// The mode of a file, a symbolic link and a private file's permissions come back.
    #[cfg(unix)]
    #[test]
    fn undo_restores_links_and_modes() {
        use std::os::unix::fs::PermissionsExt;
        let repo = repo();
        let root = &repo.0;
        std::fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(root.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("run.sh", root.join("link")).unwrap();
        std::fs::write(root.join("secret.cfg"), "secret\n").unwrap();
        std::fs::set_permissions(
            root.join("secret.cfg"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::remove_file(root.join("run.sh")).unwrap();
        std::fs::write(root.join("run.sh"), "changed\n").unwrap();
        std::fs::remove_file(root.join("link")).unwrap();
        std::fs::write(root.join("link"), "a file now\n").unwrap();
        std::fs::write(root.join("secret.cfg"), "changed\n").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        let mode = |name: &str| {
            std::fs::symlink_metadata(root.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("run.sh") & 0o111, 0o111, "{:o}", mode("run.sh"));
        assert_eq!(
            std::fs::read_link(root.join("link")).unwrap(),
            Path::new("run.sh")
        );
        assert_eq!(mode("secret.cfg"), 0o600);
    }

    /// A file git was told to assume unchanged is read all the same: the index is not what the
    /// user has.
    #[test]
    fn undo_restores_what_a_file_held_though_git_assumes_it_unchanged() {
        let repo = repo();
        let root = &repo.0;
        run(root, &["config", "core.autocrlf", "false"]);
        run(root, &["update-index", "--assume-unchanged", "stashed.txt"]);
        std::fs::write(root.join("stashed.txt"), "the user's edit\n").unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::write(root.join("stashed.txt"), "agent, and longer than before\n").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("stashed.txt")).unwrap(),
            "the user's edit\n"
        );
    }

    /// Makes git unable to store the untracked file `name` (also for a user who may read
    /// anything): a file stands where the folder of its object would be.
    fn unstorable(root: &Path, name: &str) {
        for attempt in 0.. {
            std::fs::write(root.join(name), format!("cannot be stored {attempt}\n")).unwrap();
            let id = run(root, &["hash-object", "--no-filters", name]);
            let folder = root.join(".git/objects").join(&id[..2]);
            if !folder.exists() {
                std::fs::write(folder, "in the way").unwrap();
                return;
            }
        }
    }

    #[test]
    fn one_file_that_cannot_be_stored_does_not_cost_the_checkpoint() {
        let repo = repo();
        let root = &repo.0;
        unstorable(root, "locked.txt");
        let (taken, _) = checkpoint(root);
        let kept = std::fs::read_to_string(root.join("locked.txt")).unwrap();
        std::fs::write(root.join("unstaged.txt"), "agent\n").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(report.restored, ["unstaged.txt"]);
        assert_eq!(
            std::fs::read_to_string(root.join("locked.txt")).unwrap(),
            kept
        );
        assert!(report.left.is_empty(), "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert_eq!(report.skipped[0].0, "locked.txt");
    }

    /// A very large file git does not track is not copied into the repository.
    #[test]
    fn a_very_large_untracked_file_is_not_copied_into_the_repository() {
        let repo = repo();
        let root = &repo.0;
        // Sparse: its length is over the limit, its blocks are not written.
        std::fs::File::create(root.join("disk.img"))
            .unwrap()
            .set_len(100 * 1024 * 1024 + 1)
            .unwrap();
        let (taken, _) = checkpoint(root);
        let unrecorded: Vec<_> = taken.unrecorded().collect();
        assert_eq!(unrecorded.len(), 1, "{unrecorded:?}");
        assert_eq!(unrecorded[0].0, "disk.img");
        assert!(unrecorded[0].1.contains("100 MiB"), "{unrecorded:?}");
        std::fs::write(root.join("disk.img"), "made small by the turn").unwrap();
        let report = restore(&taken).unwrap();
        assert!(report.left.is_empty(), "{report:?}");
        assert_eq!(report.skipped[0].0, "disk.img", "{report:?}");
        assert!(root.join("disk.img").exists());
    }

    /// In the middle of a conflicted merge there is a checkpoint all the same, and undo brings
    /// the conflict back.
    #[test]
    fn a_checkpoint_and_undo_work_with_an_unmerged_index() {
        let repo = repo();
        let root = &repo.0;
        run(root, &["add", "-A"]);
        run(root, &["commit", "-qm", "all"]);
        run(root, &["checkout", "-q", "-b", "other"]);
        std::fs::write(root.join("staged.txt"), "theirs\n").unwrap();
        run(root, &["commit", "-qam", "theirs"]);
        run(root, &["checkout", "-q", "-"]);
        std::fs::write(root.join("staged.txt"), "ours\n").unwrap();
        run(root, &["commit", "-qam", "ours"]);
        let merge = Command::new("git")
            .current_dir(root)
            .envs(AUTHOR)
            .args(["merge", "-q", "other"])
            .output()
            .unwrap();
        assert!(!merge.status.success(), "{merge:?}");
        let unmerged = || run(root, &["ls-files", "-u"]);
        let before = unmerged();
        assert!(before.contains("staged.txt"), "{before}");
        let conflicted = std::fs::read(root.join("staged.txt")).unwrap();
        let (taken, _) = checkpoint(root);
        std::fs::write(root.join("staged.txt"), "resolved by the turn\n").unwrap();
        run(root, &["add", "staged.txt"]);
        assert!(unmerged().is_empty());
        let report = restore(&taken).unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(unmerged(), before);
        assert_eq!(std::fs::read(root.join("staged.txt")).unwrap(), conflicted);
    }

    #[test]
    fn what_a_dead_session_left_is_pruned_once_it_is_old() {
        let repo = repo();
        let root = &repo.0;
        let tree = run(root, &["write-tree"]);
        let leftover = |name: &str, date: &str| {
            let output = Command::new("git")
                .current_dir(root)
                .envs(AUTHOR)
                .env("GIT_COMMITTER_DATE", date)
                .args(["commit-tree", tree.trim(), "-m", "left behind"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let commit = String::from_utf8(output.stdout).unwrap();
            run(root, &["update-ref", name, commit.trim()]);
        };
        let now = std::time::SystemTime::now();
        let seconds = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let old = seconds - STALE_AFTER.as_secs() - 3600;
        leftover("refs/ish/undo/dead-session", &format!("{old} +0000"));
        leftover("refs/ish/undo/live-session", &format!("{seconds} +0000"));
        let copy = |name: &str, age: std::time::Duration| {
            let path = root.join(".git").join(name);
            std::fs::write(&path, "an index").unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(now - age).unwrap();
        };
        copy("ish-undo-dead-session.index", STALE_AFTER + STALE_AFTER);
        copy("ish-undo-live-session.index", std::time::Duration::ZERO);
        let recorder = Recorder::default();
        let checkpoint = capture(root, "mine", &recorder).unwrap().unwrap();
        assert_eq!(
            refs(root).lines().collect::<Vec<_>>(),
            ["refs/ish/undo/live-session", "refs/ish/undo/mine"]
        );
        assert_eq!(
            index_copies(root),
            ["ish-undo-live-session.index", "ish-undo-mine.index"]
        );
        discard(&checkpoint);
    }

    /// `work` on a thread of its own, which must be done within the deadline: a git command whose
    /// output is not read while its input is written never ends.
    fn within_deadline<T: Send + 'static>(
        what: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work()));
        wait.recv_timeout(std::time::Duration::from_secs(180))
            .unwrap_or_else(|_| panic!("{what} did not return"))
    }

    #[test]
    fn a_checkpoint_and_undo_of_many_files_return() {
        for autocrlf in ["false", "true"] {
            let folder = repo();
            let root = folder.0.clone();
            run(&root, &["config", "core.autocrlf", autocrlf]);
            std::fs::create_dir(root.join("many")).unwrap();
            let name = |n: usize| root.join("many").join(format!("{n:0>60}"));
            for n in 0..20_000 {
                std::fs::write(name(n), "x\n").unwrap();
            }
            run(&root, &["add", "-A"]);
            let changed = name(7);
            let workspace = root.clone();
            let checkpoint = within_deadline("the checkpoint", move || checkpoint(&workspace).0);
            std::fs::write(&changed, "changed by the turn\n").unwrap();
            let report = within_deadline("/undo", move || restore(&checkpoint).unwrap());
            assert_eq!(report.restored.len(), 1, "{report:?}");
            assert_eq!(std::fs::read_to_string(&changed).unwrap(), "x\n");
        }
    }

    /// A tracked file git would convert has to be read to be recorded: the size limit is for it
    /// too.
    #[test]
    fn a_very_large_tracked_file_that_git_converts_is_not_copied_into_the_repository() {
        let folder = repo();
        let root = &folder.0;
        std::fs::write(root.join(".gitattributes"), "big.bin filter=large\n").unwrap();
        std::fs::write(root.join("big.bin"), "pointer\n").unwrap();
        run(root, &["add", "-A"]);
        run(root, &["commit", "-qm", "big"]);
        std::fs::File::options()
            .write(true)
            .open(root.join("big.bin"))
            .unwrap()
            .set_len(101 * 1024 * 1024)
            .unwrap();
        let (checkpoint, _) = checkpoint(root);
        let unrecorded: Vec<_> = checkpoint.unrecorded().collect();
        assert_eq!(unrecorded.len(), 1, "{unrecorded:?}");
        assert_eq!(unrecorded[0].0, "big.bin");
        assert!(
            unrecorded[0].1.contains("git checkout -- ':/big.bin'"),
            "{unrecorded:?}"
        );
        let id = run(root, &["hash-object", "--no-filters", "big.bin"]);
        let stored = Command::new("git")
            .current_dir(root)
            .args(["cat-file", "-e", id.trim()])
            .status()
            .unwrap();
        assert!(!stored.success(), "the file's bytes were copied");
    }

    /// Length and time do not tell two files apart: a file put where a recorded one was, with
    /// both the same, is still restored.
    #[test]
    fn a_file_replaced_by_one_of_the_same_length_and_time_is_restored() {
        let folder = repo();
        let root = &folder.0;
        let file = root.join("untracked.txt");
        age(&file, std::time::Duration::from_secs(3600));
        let time = std::fs::metadata(&file).unwrap().modified().unwrap();
        let (checkpoint, _) = checkpoint(root);
        let other = root.join("other");
        std::fs::write(&other, "UNTRACKED\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(time)
            .unwrap();
        std::fs::rename(&other, &file).unwrap();
        let report = restore(&checkpoint).unwrap();
        assert_eq!(report.restored, ["untracked.txt"], "{report:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "untracked\n");
    }

    /// "Unchanged" for git is not "the same bytes": a file git converts, by the old `crlf`
    /// attribute or because it was checked out while `core.autocrlf` was on, is read.
    #[test]
    fn undo_is_byte_exact_for_files_git_calls_unchanged_but_stores_otherwise() {
        for by_attribute in [true, false] {
            let folder = repo();
            let root = &folder.0;
            let file = root.join("lines.txt");
            if by_attribute {
                std::fs::write(root.join(".gitattributes"), "*.txt crlf\n").unwrap();
                std::fs::write(&file, "one\r\ntwo\r\n").unwrap();
                run(root, &["add", "-A"]);
            } else {
                std::fs::write(&file, "one\ntwo\n").unwrap();
                run(root, &["add", "-A"]);
                run(root, &["config", "core.autocrlf", "true"]);
                std::fs::remove_file(&file).unwrap();
                run(root, &["checkout", "--", "lines.txt"]);
                // Older than the index, so that git trusts the file's size and times.
                age(&file, std::time::Duration::from_secs(3600));
                run(root, &["update-index", "--refresh"]);
                run(root, &["config", "core.autocrlf", "false"]);
            }
            let bytes = std::fs::read(&file).unwrap();
            assert_eq!(bytes, b"one\r\ntwo\r\n");
            let (checkpoint, _) = checkpoint(root);
            std::fs::write(&file, "changed\n").unwrap();
            restore(&checkpoint).unwrap();
            assert_eq!(
                std::fs::read(&file).unwrap(),
                bytes,
                "by attribute: {by_attribute}"
            );
        }
    }

    /// The refs are shared by every worktree of a repository: a session in one does not delete
    /// the checkpoint of a live session in another.
    #[test]
    fn a_session_in_another_worktree_is_live() {
        let folder = repo();
        let root = &folder.0;
        // git cannot create a worktree at a `\\?\` path, the form `canonicalize` gives on Windows.
        let other_tree = Repo(ish_data_plane::paths::simplify_windows_verbatim_path(
            root.with_extension("worktree"),
        ));
        run(
            root,
            &["worktree", "add", "-q", &other_tree.0.to_string_lossy()],
        );
        let live = Recorder::default();
        capture(root, "idle", &live).unwrap().unwrap();
        let tree = run(root, &["rev-parse", "refs/ish/undo/idle^{tree}"]);
        let old = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - STALE_AFTER.as_secs()
            - 3600;
        let commit = Command::new("git")
            .current_dir(root)
            .envs(AUTHOR)
            .env("GIT_COMMITTER_DATE", format!("{old} +0000"))
            .args(["commit-tree", tree.trim(), "-m", "old"])
            .output()
            .unwrap();
        let commit = String::from_utf8(commit.stdout).unwrap();
        run(root, &["update-ref", "refs/ish/undo/idle", commit.trim()]);
        let there = Recorder::default();
        capture(&other_tree.0, "there", &there).unwrap().unwrap();
        assert!(refs(root).contains("refs/ish/undo/idle"), "{}", refs(root));
        drop(live);
        capture(&other_tree.0, "there", &there).unwrap().unwrap();
        assert!(!refs(root).contains("refs/ish/undo/idle"), "{}", refs(root));
    }

    /// A file system without file locks costs the owner, not the checkpoint.
    #[test]
    fn a_lock_the_file_system_does_not_support_is_gone_without() {
        let folder = repo();
        let path = folder.0.join(".git/ish-undo-x.owner");
        let unsupported = |_: &std::fs::File| Err(std::io::ErrorKind::Unsupported.into());
        assert!(Owner::taken(path.clone(), unsupported).unwrap().is_none());
        assert!(!path.exists());
        #[cfg(unix)]
        {
            let no_service =
                |_: &std::fs::File| Err(std::io::Error::from_raw_os_error(libc::ENOLCK));
            assert!(Owner::taken(path.clone(), no_service).unwrap().is_none());
        }
        let refused = |_: &std::fs::File| Err(std::io::ErrorKind::PermissionDenied.into());
        assert!(Owner::taken(path, refused).is_err());
    }

    /// What a killed session left in the workspace and in the git folder is removed once old:
    /// only its own names, and not those of a session that is still there.
    #[test]
    fn what_a_killed_session_left_is_removed_once_old() {
        let folder = repo();
        let root = &folder.0;
        let live = Recorder::default();
        capture(root, "idle", &live).unwrap().unwrap();
        let temporary = root.join(".git/ish-undo-tmp");
        std::fs::create_dir_all(&temporary).unwrap();
        let old = STALE_AFTER + std::time::Duration::from_secs(3600);
        let left = [temporary.join("1-2-3"), root.join(".ish-undo-gone+1-2-3")];
        let kept = [
            root.join(".ish-undo-idle+1-2-3"),
            root.join(".ish-undo-notes"),
            root.join(".ish-undo-gone+1-2-3.txt"),
        ];
        let fresh = root.join(".ish-undo-gone+4-5-6");
        for path in left.iter().chain(&kept) {
            std::fs::write(path, "x").unwrap();
            age(path, old);
        }
        std::fs::write(&fresh, "x").unwrap();
        let recorder = Recorder::default();
        capture(root, "other", &recorder).unwrap().unwrap();
        for path in &left {
            assert!(!path.exists(), "{}", path.display());
        }
        for path in kept.iter().chain([&fresh]) {
            assert!(path.exists(), "{}", path.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn undo_puts_a_link_to_a_folder_back_as_one() {
        use std::os::windows::fs::FileTypeExt;
        let folder = repo();
        let root = &folder.0;
        std::fs::create_dir(root.join("target")).unwrap();
        let link = root.join("link");
        std::os::windows::fs::symlink_dir("target", &link).unwrap();
        let (checkpoint, _) = checkpoint(root);
        std::fs::remove_dir(&link).unwrap();
        restore(&checkpoint).unwrap();
        let found = std::fs::symlink_metadata(&link).unwrap();
        assert!(found.file_type().is_symlink_dir());
    }

    /// git walks up from a folder whose `.git` it cannot use: that commit is not the folder's.
    #[test]
    fn a_folder_with_an_unusable_git_folder_has_no_commit_of_its_own() {
        let folder = repo();
        let nested = folder.0.join("nested");
        std::fs::create_dir_all(nested.join(".git")).unwrap();
        assert_eq!(nested_head(&nested), None);
        std::fs::remove_dir(nested.join(".git")).unwrap();
        run(&nested, &["init", "-q"]);
        run(&nested, &["commit", "-qm", "own", "--allow-empty"]);
        let own = run(&nested, &["rev-parse", "HEAD"]);
        assert_eq!(nested_head(&nested).as_deref(), Some(own.trim()));
    }

    /// A Ctrl-C reaches the terminal's foreground group: what `/undo` runs is not in it.
    #[cfg(unix)]
    #[test]
    fn what_undo_runs_is_outside_the_terminals_process_group() {
        use std::os::unix::fs::PermissionsExt;
        let folder = repo();
        let root = &folder.0;
        let (checkpoint, _) = checkpoint(root);
        // git runs this hook while it compares the files; it notes its process group.
        let hook = root.join(".git/group-hook");
        std::fs::write(
            &hook,
            "#!/bin/sh\nps -o pgid= -p $$ >> \"$(dirname \"$0\")/groups\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        run(root, &["config", "core.fsmonitor", &hook.to_string_lossy()]);
        std::fs::write(root.join("unstaged.txt"), "changed\n").unwrap();
        restore(&checkpoint).unwrap();
        let groups = std::fs::read_to_string(root.join(".git/groups")).expect("the hook ran");
        // SAFETY: `getpgrp` only reads the process's group.
        let own = unsafe { libc::getpgrp() }.to_string();
        assert!(!groups.lines().any(|group| group.trim() == own), "{groups}");
    }

    /// What was hashed is remembered only once a ref holds it.
    #[test]
    fn a_checkpoint_that_fails_remembers_no_object() {
        let folder = repo();
        let root = &folder.0;
        age(
            &root.join("untracked.txt"),
            std::time::Duration::from_secs(3600),
        );
        std::fs::create_dir_all(root.join(".git/refs/ish/undo")).unwrap();
        let lock = root.join(".git/refs/ish/undo/locked.next.lock");
        std::fs::write(&lock, "").unwrap();
        let recorder = Recorder::default();
        assert!(capture(root, "locked", &recorder).is_err());
        assert!(recorder.cache().is_empty());
        std::fs::remove_file(lock).unwrap();
        capture(root, "locked", &recorder).unwrap().unwrap();
        assert!(!recorder.cache().is_empty());
    }

    /// 5,000 untracked files; the one in the middle is gone by the time it is stored.
    fn many_files() -> Repo {
        let folder = repo();
        let many = folder.0.join("many");
        std::fs::create_dir(&many).unwrap();
        for n in 0..5000 {
            std::fs::write(many.join(format!("{n:04}")), format!("{n}\n")).unwrap();
        }
        folder
    }

    #[test]
    fn one_file_that_cannot_be_stored_does_not_cost_a_process_for_each_file() {
        let folder = many_files();
        let gone = folder.0.join("many/2500");
        BEFORE_STORE.set(Some(Box::new(move || std::fs::remove_file(gone).unwrap())));
        GIT_CALLS.set(0);
        let checkpoint = capture(&folder.0, "test", &Recorder::default())
            .unwrap()
            .unwrap();
        assert!(GIT_CALLS.get() < 50, "{}", GIT_CALLS.get());
        let unrecorded: Vec<_> = checkpoint.unrecorded().map(|(path, _)| path).collect();
        assert_eq!(unrecorded, ["many/2500"]);
    }

    #[test]
    fn a_cancel_while_files_are_stored_stops_the_checkpoint() {
        let folder = many_files();
        let recorder = Recorder::default();
        let held = capture(&folder.0, "test", &recorder).unwrap().unwrap();
        let before = refs(&folder.0);
        std::fs::write(folder.0.join("unstaged.txt"), "changed\n").unwrap();
        for n in 0..5000 {
            std::fs::write(folder.0.join(format!("many/{n:04}")), "again\n").unwrap();
        }
        let cancel = CancellationToken::new();
        let at_cancel = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (token, seen) = (cancel.clone(), at_cancel.clone());
        BEFORE_STORE.set(Some(Box::new(move || {
            token.cancel();
            seen.store(GIT_CALLS.get(), std::sync::atomic::Ordering::SeqCst);
        })));
        let taken = prepare(&folder.0, "test", &recorder, &cancel);
        assert_eq!(taken.err().as_deref(), Some("cancelled"));
        let after = GIT_CALLS.get() - at_cancel.load(std::sync::atomic::Ordering::SeqCst);
        assert!(after < 5, "{after}");
        assert_eq!(refs(&folder.0), before);
        restore(&held).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.0.join("many/0000")).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn the_temporary_copy_of_an_old_index_is_new() {
        let folder = repo();
        let index = folder.0.join(".git/index");
        age(&index, STALE_AFTER + STALE_AFTER);
        let copy = TempIndex::copy_of(&folder.0, &index).unwrap();
        assert!(!stale(&std::fs::metadata(&copy.0)));
    }

    #[cfg(unix)]
    #[test]
    fn file_names_are_printed_escaped_and_the_command_quotes_them() {
        let folder = repo();
        let root = &folder.0;
        let name = "a$(x)'\u{1b}";
        std::fs::write(root.join(name), "x").unwrap();
        run(root, &["add", name]);
        std::fs::File::options()
            .write(true)
            .open(root.join(name))
            .unwrap()
            .set_len(LARGEST_COPIED + 1)
            .unwrap();
        let (checkpoint, _) = checkpoint(root);
        let (path, reason) = checkpoint.unrecorded().next().unwrap();
        assert_eq!(path, "a$(x)'\\u{1b}");
        assert!(
            reason.contains("`git checkout -- ':/a$(x)'\\''\\u{1b}'`"),
            "{reason}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_ended_by_a_signal_is_told_from_git_failing() {
        let folder = repo();
        let die = ["-c", "alias.die=!kill -KILL $PPID", "die"];
        let killed = git(&folder.0, None, &die, None).unwrap_err();
        assert!(ended_by_signal(&killed), "{killed}");
        let failed = git(&folder.0, None, &["no-such-command"], None).unwrap_err();
        assert!(!ended_by_signal(&failed), "{failed}");
    }
}

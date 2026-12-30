//! What the workspace holds: one file looked at, and all of its folders listed.
//!
//! In a git repository the files are those git tracks and those it does not ignore; in a folder
//! without git, all of them but dependency and cache folders, up to a limit. A repository inside
//! another (a submodule or not) is listed as a repository of its own. A file that looks as it did
//! when it was last read is not read again.

use super::git::{self, Repository};
use super::objects::{hash, Objects, DISK_FULL, PIECE};
use super::paths::Reached;
use super::reasons::Why;
use super::spot::{Kind, Spot};
use super::{paths, ContentId, Limits, State};
use ish_data_plane::events::RecordReason;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

/// The most repositories one scan lists.
const MOST_REPOSITORIES: usize = 64;
/// How long ago a file must have been written for its time to tell the next write from it.
pub(super) const SETTLED_AFTER: Duration = Duration::from_secs(3);
/// How long after a file's date it may have changed for git's word on it to be taken where git
/// does not see that change: longer than writing one file at a checkout takes.
const WRITTEN_WITHIN: Duration = Duration::from_secs(2);
/// Dependency and cache folders a folder without git (and so without ignore rules) is watched
/// without. One with a `CACHEDIR.TAG` file is left out as well.
const UNWATCHED: &[&str] = &["node_modules", ".venv", "venv", "__pycache__"];
const CACHE_FOLDER: &str = "a dependency or cache folder";

fn nanos(time: std::io::Result<SystemTime>) -> i64 {
    time.ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

/// How long a scan goes on once it is told to stop: an ordinary workspace is listed well within
/// this, so what a cancelled command did is still recorded there.
const STOP_GRACE: Duration = Duration::from_millis(250);

/// Ends a scan once what it is for was cancelled, or its session closes.
#[derive(Debug, Default)]
pub(crate) struct Stop {
    tokens: Vec<CancellationToken>,
    grace: Duration,
    /// When a scan first saw that one of them was cancelled.
    seen: OnceLock<Instant>,
    stopped: AtomicBool,
}

/// What ends a repository's commands is no part of which repository it is.
impl PartialEq for Stop {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Stop {}

impl Stop {
    pub(crate) fn when(tokens: Vec<CancellationToken>) -> Arc<Self> {
        let grace = STOP_GRACE;
        #[cfg(test)]
        let grace = match super::hooks::STOP_AT_ONCE.get() {
            true => Duration::ZERO,
            // (however slow the machine: still nothing of no grace)
            false => grace * super::hooks::GRACE_TIMES.get(),
        };
        Arc::new(Self {
            tokens,
            grace,
            ..Self::default()
        })
    }

    /// Whether the scan ends here. Once it has, it has for all who ask.
    pub(crate) fn now(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        let due = self.tokens.iter().any(CancellationToken::is_cancelled)
            && self.seen.get_or_init(Instant::now).elapsed() >= self.grace;
        if due {
            self.stopped.store(true, Ordering::Relaxed);
        }
        due
    }

    /// Whether something was left out because of this.
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// What tells that a file is still the one that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Seen {
    len: u64,
    modified: i64,
    /// The file's number, and on Windows that of its volume (elsewhere 0).
    number: u64,
    volume: u32,
    /// When anything of the file changed last, its name and its dates included: no program sets
    /// this back by accident. 0, as for the number: the file system does not tell.
    changed: i64,
    mode: u32,
}

impl Seen {
    #[cfg(unix)]
    fn of(found: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: found.len(),
            modified: nanos(found.modified()),
            number: found.ino(),
            volume: 0,
            changed: found
                .ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(found.ctime_nsec()),
            mode: mode_of(found),
        }
    }

    /// Of a file whose number and change time cannot be asked for.
    #[cfg(not(unix))]
    fn of(found: &std::fs::Metadata) -> Self {
        Self {
            len: found.len(),
            modified: nanos(found.modified()),
            number: 0,
            volume: 0,
            changed: 0,
            mode: mode_of(found),
        }
    }

    pub(crate) fn of_file(file: &std::fs::File) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(by_handle(file)?.1)
        }
        #[cfg(not(windows))]
        {
            Ok(Self::of(&file.metadata()?))
        }
    }

    /// What is at `path`, itself when it is a link.
    pub(crate) fn at(path: &Path) -> std::io::Result<(Kind, Self)> {
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        #[cfg(windows)]
        if let Some(found) = opened(path, 0x0220_0000) {
            return Ok(found);
        }
        let found = std::fs::symlink_metadata(path)?;
        Ok((Kind::of(&found), Self::of(&found)))
    }

    /// The file `path` leads to, also through links.
    pub(crate) fn through(path: &Path) -> std::io::Result<Self> {
        // FILE_FLAG_BACKUP_SEMANTICS
        #[cfg(windows)]
        if let Some((_, seen)) = opened(path, 0x0200_0000) {
            return Ok(seen);
        }
        Ok(Self::of(&std::fs::metadata(path)?))
    }

    /// Whether a file that looks the same later is the same. Without a number or a change time
    /// it may be another of the same length and date.
    pub(crate) fn proves(&self) -> bool {
        #[cfg(test)]
        if super::hooks::UNPROVEN.lock().contains(&self.number) {
            return false;
        }
        cfg!(unix) || self.number != 0 && self.changed != 0
    }

    /// Whether git, which calls the file unchanged, would have noticed another in its place. On
    /// Windows git knows its length and its date only, and a file put there with the date of the
    /// one before (renamed into place, or its date set back) says so by the time it changed.
    fn git_knows(&self) -> bool {
        let within = i64::try_from(WRITTEN_WITHIN.as_nanos()).unwrap_or(i64::MAX);
        cfg!(unix) || self.changed <= self.modified.saturating_add(within)
    }

    /// Whether the file seen as `now` is the one seen as this.
    pub(crate) fn is(&self, now: &Self) -> bool {
        self == now && self.proves()
    }

    #[cfg(unix)]
    pub(crate) fn of_stat(found: &libc::stat) -> Self {
        // the types differ between systems
        #[allow(clippy::unnecessary_cast)]
        let nanos =
            |seconds: i64, nanos: i64| seconds.saturating_mul(1_000_000_000).saturating_add(nanos);
        #[allow(clippy::unnecessary_cast)]
        Self {
            len: found.st_size as u64,
            // as `nanos` has it for a time before 1970
            modified: nanos(found.st_mtime as i64, found.st_mtime_nsec as i64).max(0),
            number: found.st_ino as u64,
            volume: 0,
            changed: nanos(found.st_ctime as i64, found.st_ctime_nsec as i64),
            mode: found.st_mode as u32 & 0o777,
        }
    }

    /// Whether the next write may carry the same times.
    pub(crate) fn too_recent(&self) -> bool {
        let now = nanos(Ok(SystemTime::now()));
        #[cfg(test)]
        let now = now + super::hooks::AHEAD_MS.get() * 1_000_000;
        let last = self.modified.max(self.changed);
        now.saturating_sub(last) < i64::try_from(SETTLED_AFTER.as_nanos()).unwrap_or(i64::MAX)
    }

    #[cfg(test)]
    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    fn stamp(&self) -> String {
        format!("{}-{}-{}", self.len, self.modified, self.number)
    }
}

/// Opens what is at `path` to look at it, whoever has it open: `None` when that is refused.
#[cfg(windows)]
fn opened(path: &Path, flags: u32) -> Option<(Kind, Seen)> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        // FILE_READ_ATTRIBUTES
        .access_mode(0x80)
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        .share_mode(7)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    let (attributes, seen) = by_handle(&file).ok()?;
    // FILE_ATTRIBUTE_REPARSE_POINT: a link, or what an extension of the file system made of a file
    let kind = if attributes & 0x400 != 0 {
        Kind::of(&file.metadata().ok()?)
    // FILE_ATTRIBUTE_DIRECTORY
    } else if attributes & 0x10 != 0 {
        Kind::Folder
    } else {
        Kind::File
    };
    Some((kind, seen))
}

/// The attributes of an open file, and what tells it from others.
#[cfg(windows)]
fn by_handle(file: &std::fs::File) -> std::io::Result<(u32, Seen)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(file: RawHandle, info: *mut u32) -> i32;
        fn GetFileInformationByHandleEx(
            file: RawHandle,
            class: i32,
            info: *mut i64,
            size: u32,
        ) -> i32;
    }
    // BY_HANDLE_FILE_INFORMATION: attributes, three times, the volume's serial number, the size,
    // the number of links, the file's number.
    let mut info = [0u32; 13];
    // SAFETY: an open handle and a buffer of the structure's size.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // FILE_BASIC_INFO: created, accessed, written, changed, attributes.
    let mut basic = [0i64; 5];
    // SAFETY: an open handle and an aligned buffer of the structure's size; 0 is FileBasicInfo.
    let told =
        unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 0, basic.as_mut_ptr(), 40) };
    let pair = |high: usize, low: usize| u64::from(info[high]) << 32 | u64::from(info[low]);
    // from 100 ns since 1601 to ns since 1970
    let nanos = |time: i64| {
        time.saturating_sub(116_444_736_000_000_000)
            .saturating_mul(100)
            .max(0)
    };
    let seen = Seen {
        len: pair(8, 9),
        modified: nanos(i64::try_from(pair(6, 5)).unwrap_or(0)),
        number: pair(11, 12),
        volume: info[7],
        changed: if told == 0 { 0 } else { nanos(basic[3]) },
        // FILE_ATTRIBUTE_READONLY
        mode: if info[0] & 1 == 0 { 0o644 } else { 0o444 },
    };
    Ok((info[0], seen))
}

/// The permission bits recorded for a file.
pub(crate) fn mode_of(found: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        std::os::unix::fs::PermissionsExt::mode(&found.permissions()) & 0o777
    }
    #[cfg(not(unix))]
    {
        if found.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

/// How the bytes of a file that is looked at are kept.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Not at all: only their name is wanted.
    No,
    Yes,
    /// And they are on the disk before anything replaces the file.
    Flushed,
}

/// What stands at a path that is a folder.
pub(crate) const A_FOLDER: Why = Why::known(RecordReason::SpecialFile, "a folder");

/// Why a file has no copy when a scan's time or space was used up before it.
pub(crate) const TOO_SLOW: Why = Why::known(
    RecordReason::TooSlow,
    "copying the workspace before the command took too long, and this file was not reached",
);

/// What one reading of a file found.
struct Read {
    seen: Seen,
    name: String,
    size: u64,
    uncopied: Option<Why>,
}

/// One reading of the file, piece by piece: its bytes are named and copied on the way. `None`
/// when it changed meanwhile.
fn read_once(spot: &Spot, objects: &Objects, keep: Keep) -> std::io::Result<Option<Read>> {
    use std::io::Read as _;
    let mut file = spot.open()?;
    let before = Seen::of_file(&file)?;
    let mut intake = objects.intake(keep != Keep::No, before.len);
    let room = usize::try_from(before.len)
        .unwrap_or(PIECE)
        .saturating_add(1);
    let mut piece = vec![0; room.clamp(1024, PIECE)];
    let mut length = 0;
    loop {
        match file.read(&mut piece) {
            Ok(0) => break,
            Ok(count) => {
                length += count as u64;
                if length > before.len {
                    break;
                }
                intake.take(&piece[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    super::hooks::at("read", &spot.path);
    let after = Seen::of_file(&file)?;
    let (_, there) = spot.kind()?;
    if before != after || after != there || length != after.len {
        return Ok(None);
    }
    let (name, size, uncopied) = intake.end(keep == Keep::Flushed);
    Ok(Some(Read {
        seen: after,
        name,
        size,
        uncopied,
    }))
}

/// A file whose bytes were not read, for the reason `why`.
fn unread(seen: Seen, why: Why) -> State {
    State::File {
        id: ContentId::Stamp(seen.stamp()),
        size: seen.len,
        mode: seen.mode,
        uncopied: Some(why),
    }
}

/// What is at `path` now, and what tells later whether it is still the same.
pub(crate) fn look(
    path: &Path,
    limits: &Limits,
    objects: &Objects,
    keep: Keep,
) -> (State, Option<Seen>) {
    look_in(&Spot::at_path(path), limits, objects, keep)
}

/// As [`look`], for a file named by its open folder.
pub(crate) fn look_in(
    spot: &Spot,
    limits: &Limits,
    objects: &Objects,
    keep: Keep,
) -> (State, Option<Seen>) {
    let other = |what: Why| (State::Other(what), None);
    let special = |what| other(Why::known(RecordReason::SpecialFile, what));
    let (kind, seen) = match spot.kind() {
        Ok(found) => found,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return (State::Absent, None);
        }
        Err(error) => {
            return other(Why::io(
                "it cannot be looked at",
                &error,
                RecordReason::Permission,
            ))
        }
    };
    match kind {
        Kind::File => {}
        Kind::Folder => return other(A_FOLDER),
        Kind::Other => return special("neither a file, a folder nor a link"),
        Kind::Link(folder) => {
            return match spot.read_link() {
                Ok(target) => match paths::stored(&target) {
                    Some(target) => (State::Link { target, folder }, None),
                    None => special("a link whose target is not valid text"),
                },
                Err(error) => other(Why::io(
                    "a link that cannot be read",
                    &error,
                    RecordReason::Permission,
                )),
            };
        }
    }
    if paths::stored(&spot.path).is_some_and(|path| paths::holds_credentials(&path)) {
        return (unread(seen, paths::CREDENTIALS), Some(seen));
    }
    if seen.len > limits.file_bytes {
        let why = format!("larger than {} MiB", limits.file_bytes / (1024 * 1024));
        let why = Why::new(RecordReason::TooLarge, why);
        return (unread(seen, why), Some(seen));
    }
    for _ in 0..3 {
        match read_once(spot, objects, keep) {
            Ok(Some(read)) => {
                return (
                    State::File {
                        id: ContentId::Sha(read.name),
                        size: read.size,
                        mode: read.seen.mode,
                        uncopied: read.uncopied,
                    },
                    Some(read.seen),
                );
            }
            Ok(None) => {}
            Err(error) => {
                let why = Why::io("it cannot be read", &error, RecordReason::Permission);
                return (unread(seen, why), Some(seen));
            }
        }
    }
    let why = Why::known(RecordReason::TooSlow, "it kept changing while it was read");
    (unread(seen, why), Some(seen))
}

/// What one scan may spend on reading files.
struct Budget<'a> {
    began: Instant,
    bytes: AtomicU64,
    limits: &'a Limits,
    objects: &'a Objects,
}

impl Budget<'_> {
    /// Whether the file is still read.
    fn allows(&self, seen: &Seen) -> bool {
        let size = seen.len.min(self.limits.file_bytes);
        let allowed = self.began.elapsed() <= self.limits.scan_time
            && self.bytes.fetch_add(size, Ordering::Relaxed) + size <= self.limits.scan_bytes;
        if !allowed && seen.proves() {
            self.objects.slow();
        } else if !allowed {
            self.objects.read_again();
        }
        allowed
    }
}

/// Whether the file found as `now` still is what the session left as `last`. One that was not
/// read is known by its size and time only.
pub(crate) fn is_still(now: &State, seen: Option<Seen>, last: &State) -> bool {
    if now.same(last) {
        return true;
    }
    match (last, seen) {
        (
            State::File {
                id: ContentId::Stamp(stamp),
                mode,
                uncopied: Some(why),
                ..
            },
            Some(seen),
        ) => *why == TOO_SLOW && *stamp == seen.stamp() && *mode == seen.mode && seen.proves(),
        _ => false,
    }
}

/// One file as a scan found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) state: State,
    pub(crate) seen: Option<Seen>,
    /// The file must be read again: it was written so recently that a later write may look the
    /// same.
    #[serde(default)]
    pub(crate) again: bool,
    /// That was not done when it was due: the state may be older than the last look.
    #[serde(default)]
    pub(crate) old: bool,
}

impl Entry {
    /// How the file looks for as long as it is what `last` says, when that can be told.
    pub(crate) fn proof_of(&self, last: &State) -> Option<Seen> {
        let read = !self.again && !self.old && self.state.same(last);
        self.seen.filter(|seen| read && seen.proves())
    }
}

/// The files of the workspace at one time, by stored path.
pub(crate) type View = HashMap<Vec<u8>, Entry>;

/// What a scan found.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub(crate) view: View,
    /// What names the ignore rules and the repositories that decided which files are listed: a
    /// file new to the list under other rules may have been there before.
    pub(crate) rules: String,
    /// Each repository's `HEAD` and what names its index, by the folder that is watched.
    pub(crate) heads: BTreeMap<String, (String, String)>,
    /// What is not watched, with the reason. The view holds what was known of it before, which
    /// may be old.
    pub(crate) unwatched: Vec<(Vec<u8>, Why)>,
    /// The repository tops by folder, to read a file's object from.
    pub(crate) tops: BTreeSet<PathBuf>,
}

/// A file to look at: its stored path, and the object of a tracked file.
struct Candidate {
    path: Vec<u8>,
    name: Vec<u8>,
    tracked: bool,
}

/// What a first look, without reading, made of a candidate.
enum First {
    Absent,
    /// It looks as it did.
    Known(Entry),
    /// Not a file: looked at whole.
    Whole(Entry),
    /// A file to read, or to find unchanged.
    Read(Seen),
}

struct Scanner<'a> {
    before: &'a View,
    limits: &'a Limits,
    objects: &'a Objects,
    /// The store file ([`paths::of_store`]), which is not the workspace's.
    store: &'a [u8],
    scan: Scan,
    rules: BTreeSet<String>,
    repositories: usize,
    budget: Budget<'a>,
    /// Files an earlier scan had no time for are read now.
    more: bool,
    /// The folders given up on: what was known of them stays as it was.
    left: Vec<Vec<u8>>,
    stop: Arc<Stop>,
}

/// Lists `folders` (canonical, none inside another). `before` is what the last scan found.
/// `more`: files that scan had no time to copy are copied now, as far as the time goes.
/// `None`: it was told to `stop`, and nothing can be said of what it did not get to.
pub(crate) fn scan(
    folders: &[PathBuf],
    before: &View,
    limits: &Limits,
    objects: &Objects,
    store: &[u8],
    more: bool,
    stop: Arc<Stop>,
) -> Option<Scan> {
    let mut scanner = Scanner {
        before,
        limits,
        objects,
        store,
        scan: Scan::default(),
        rules: BTreeSet::new(),
        repositories: 0,
        budget: Budget {
            began: Instant::now(),
            bytes: AtomicU64::new(0),
            limits,
            objects,
        },
        more,
        left: Vec::new(),
        stop,
    };
    for folder in folders {
        if scanner.stop.now() {
            return None;
        }
        if !folder.is_dir() {
            scanner.leave(
                folder,
                Why::known(RecordReason::FolderMissing, "the folder is not there"),
            );
            continue;
        }
        if let Some(why) = git::not_ours(folder) {
            scanner.leave(folder, why);
            continue;
        }
        match git::repository(folder) {
            Some(repository) => scanner.repository(repository, folder),
            None => scanner.plain(folder),
        }
    }
    scanner.rest();
    if scanner.stop.stopped() {
        return None;
    }
    for (path, entry) in &scanner.scan.view {
        if path.ends_with(b"/.gitignore") {
            let rule = match &entry.state {
                // the same bytes may be named by their git object or by their hash
                State::File { size, .. } if entry.seen.is_some_and(|seen| seen.proves()) => {
                    format!("{size} {:?}", entry.seen)
                }
                State::File {
                    id: ContentId::Sha(name),
                    ..
                } if !entry.old => name.clone(),
                State::File { .. } => unlike_any(),
                other => format!("{other:?}"),
            };
            scanner
                .rules
                .insert(format!("{} {rule}", paths::shown(path)));
        }
    }
    // what was not watched and now is was there before as well
    for (path, why) in &scanner.scan.unwatched {
        scanner
            .rules
            .insert(format!("{} {why}", paths::shown(path)));
    }
    let rules: Vec<&str> = scanner.rules.iter().map(String::as_str).collect();
    scanner.scan.rules = hash(rules.join("\n").as_bytes());
    Some(scanner.scan)
}

/// Runs `work` for each item on a few threads, in order.
pub(crate) fn each<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    let size = items.len().div_ceil(threads).max(256);
    if items.len() <= size {
        return items.iter().map(work).collect();
    }
    let work = &work;
    std::thread::scope(|scope| {
        let parts: Vec<_> = items
            .chunks(size)
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Vec<R>>()))
            .collect();
        parts
            .into_iter()
            .flat_map(|part| {
                part.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

impl Scan {
    /// Why what the view says of `path` may be old, if so: nobody looked there at this scan.
    pub(crate) fn old(&self, path: &[u8]) -> Option<Why> {
        let within = |(folder, _): &(Vec<u8>, Why)| paths::relative(path, folder).is_some();
        if self.unwatched.iter().any(within) {
            Some(Why::known(
                RecordReason::FolderMissing,
                "the folder was not watched when the command began",
            ))
        } else if self.view.get(path).is_some_and(|entry| entry.old) {
            Some(Why::known(
                RecordReason::TooSlow,
                "there was no time to read the file before the command began",
            ))
        } else {
            None
        }
    }
}

impl Scanner<'_> {
    /// `folder` is not watched: what was known of it stays, so that nothing in it is taken for
    /// changed.
    fn leave(&mut self, folder: &Path, why: Why) {
        let Some(folder) = paths::stored(folder) else {
            return;
        };
        for (path, entry) in self.before {
            if paths::relative(path, &folder).is_some() {
                self.scan.view.insert(path.clone(), entry.clone());
            }
        }
        self.left.push(folder.clone());
        self.scan.unwatched.push((folder, why));
    }

    fn repository(&mut self, mut repo: Repository, folder: &Path) {
        repo.until = Some(self.budget.began + self.limits.scan_time);
        repo.stop = self.stop.clone();
        #[cfg(test)]
        {
            repo.limit = super::hooks::GIT_LIMIT.get();
        }
        self.repositories += 1;
        if self.repositories > MOST_REPOSITORIES {
            let why = format!("more than {MOST_REPOSITORIES} repositories in the workspace");
            self.leave(folder, Why::new(RecordReason::TooManyFiles, why));
            return;
        }
        let Some(top) = paths::stored(&repo.top) else {
            self.leave(
                folder,
                Why::known(RecordReason::SpecialFile, "its path is not valid text"),
            );
            return;
        };
        let stamp = repo.index_stamp();
        // five questions that do not depend on each other
        let (index, untracked, head, excludes, ignored) = std::thread::scope(|scope| {
            let excludes = scope.spawn(|| git::excludes_file(&repo, ignore_files(&repo)));
            let untracked = scope.spawn(|| git::untracked(&repo));
            let head = scope.spawn(|| git::head(&repo.top));
            let ignored = scope.spawn(|| git::ignored_rules(&repo));
            let index = git::staged(&repo);
            (
                index,
                untracked.join(),
                head.join(),
                excludes.join(),
                ignored.join(),
            )
        });
        super::hooks::at("listed", &repo.top);
        let untracked = untracked.unwrap_or_else(|_| {
            Err(Why::known(
                RecordReason::GitFailed,
                "git ls-files could not be run",
            ))
        });
        let ignored = ignored.unwrap_or_else(|_| {
            Err(Why::known(
                RecordReason::GitFailed,
                "git ls-files could not be run",
            ))
        });
        let ((index, index_name), untracked, ignored) = match (index, untracked, ignored) {
            (Ok(index), Ok(untracked), Ok(ignored)) => (index, untracked, ignored),
            (Err(error), ..) | (_, Err(error), _) | (.., Err(error)) => {
                self.leave(folder, error);
                return;
            }
        };
        self.rules.insert(paths::shown(&top));
        let excludes = excludes.unwrap_or_default();
        let ignored = git::fields(&ignored)
            .filter(|name| !name.ends_with(b"/"))
            .map(|name| paths::from_stored(&paths::below(&top, name)));
        // those above the folder decide too
        let above = folder.ancestors().skip(1);
        let above = above
            .take_while(|above| above.starts_with(&repo.top))
            .map(|above| above.join(".gitignore"));
        let rules = ignore_files(&repo).into_iter().chain(excludes);
        for file in rules.chain(ignored).chain(above) {
            let rule = rule_of(&file);
            self.rules.insert(format!("{} {rule}", file.display()));
        }
        self.scan.heads.insert(
            folder.to_string_lossy().into_owned(),
            (head.unwrap_or_default(), index_name),
        );
        self.scan.tops.insert(repo.top.clone());

        let mut nested = Vec::new();
        let mut candidates = Vec::with_capacity(index.len());
        for (name, entry) in &index {
            if entry.mode == git::NESTED_REPOSITORY {
                nested.push(paths::below(&top, name));
            } else {
                candidates.push(Candidate {
                    path: paths::below(&top, name),
                    name: name.clone(),
                    tracked: true,
                });
            }
        }
        for name in git::fields(&untracked) {
            match name.strip_suffix(b"/") {
                Some(name) => nested.push(paths::below(&top, name)),
                None => candidates.push(Candidate {
                    path: paths::below(&top, name),
                    name: name.to_vec(),
                    tracked: false,
                }),
            }
        }
        self.look_at(candidates, Some((&repo, &index, stamp)));
        for folder in nested {
            self.nested(&paths::from_stored(&folder));
        }
    }

    /// A folder that may be a repository inside another folder that is watched.
    fn nested(&mut self, folder: &Path) {
        if std::fs::symlink_metadata(folder.join(".git")).is_err() || !paths::unlinked(folder) {
            return;
        }
        match git::repository(folder).filter(|repo| repo.prefix.is_empty()) {
            Some(repo) => self.repository(repo, folder),
            None => self.leave(
                folder,
                Why::known(
                    RecordReason::NestedRepository,
                    "git cannot use the repository in it",
                ),
            ),
        }
    }

    /// A folder without git.
    fn plain(&mut self, folder: &Path) {
        let mut candidates = Vec::new();
        let mut nested = Vec::new();
        let mut unwatched = Vec::new();
        let mut bytes = 0u64;
        let mut folders = 0usize;
        let began = Instant::now();
        let mut todo = vec![folder.to_path_buf()];
        while let Some(next) = todo.pop() {
            super::hooks::at("listing", &next);
            if self.stop.now() {
                return;
            }
            // (the folder itself is always listed: its files have limits of their own)
            if next != folder && began.elapsed() > self.limits.scan_time {
                let seconds = self.limits.scan_time.as_secs();
                let most = format!("folders that take more than {seconds} s to list");
                self.too_much(folder, RecordReason::TooSlow, &most);
                return;
            }
            let entries =
                std::fs::read_dir(&next).map(|entries| entries.flatten().collect::<Vec<_>>());
            // A cache folder says so with a file, and a repository has a `.git`: they are asked
            // for where the listing has such a name (or there is none), not of every folder.
            let may_hold = |marker: &str| {
                entries.as_ref().map_or(true, |entries| {
                    entries
                        .iter()
                        .any(|entry| entry.file_name().eq_ignore_ascii_case(marker))
                })
            };
            if next != folder {
                if may_hold("CACHEDIR.TAG") && next.join("CACHEDIR.TAG").is_file() {
                    unwatched.push((next, Why::known(RecordReason::Ignored, CACHE_FOLDER)));
                    continue;
                }
                if may_hold(".git") && next.join(".git").exists() {
                    nested.push(next);
                    continue;
                }
            }
            let entries = match entries {
                Ok(entries) => entries,
                Err(error) => {
                    let why = Why::io(
                        "the folder cannot be read",
                        &error,
                        RecordReason::Permission,
                    );
                    unwatched.push((next, why));
                    continue;
                }
            };
            for entry in entries {
                if self.stop.now() {
                    return;
                }
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    let name = entry.file_name();
                    let own =
                        paths::stored(&path).is_some_and(|path| paths::of_store(&path, self.store));
                    if own || name.eq_ignore_ascii_case(".git") {
                        continue;
                    }
                    folders += 1;
                    if folders > self.limits.plain_folders {
                        let most = format!("more than {} folders", self.limits.plain_folders);
                        self.too_much(folder, RecordReason::TooManyFiles, &most);
                        return;
                    }
                    if UNWATCHED.iter().any(|skipped| name == *skipped) {
                        unwatched.push((path, Why::known(RecordReason::Ignored, CACHE_FOLDER)));
                    } else {
                        todo.push(path);
                    }
                    continue;
                }
                let Some(stored) = paths::stored(&path) else {
                    let why = "its name is not valid text";
                    unwatched.push((path, Why::known(RecordReason::SpecialFile, why)));
                    continue;
                };
                bytes += entry
                    .metadata()
                    .map(|found| found.len())
                    .ok()
                    .filter(|len| *len <= self.limits.file_bytes)
                    .unwrap_or(0);
                candidates.push(Candidate {
                    name: Vec::new(),
                    path: stored,
                    tracked: false,
                });
                let (word, most) = if candidates.len() > self.limits.plain_files {
                    (
                        RecordReason::TooManyFiles,
                        format!("more than {} files", self.limits.plain_files),
                    )
                } else if bytes > self.limits.plain_bytes {
                    (
                        RecordReason::TooLarge,
                        format!("more than {} MiB", self.limits.plain_bytes / (1024 * 1024)),
                    )
                } else {
                    continue;
                };
                self.too_much(folder, word, &most);
                return;
            }
        }
        for (path, why) in unwatched {
            self.leave(&path, why);
        }
        self.look_at(candidates, None);
        for folder in nested {
            self.nested(&folder);
        }
    }

    /// A folder without git that holds `most` is not watched.
    fn too_much(&mut self, folder: &Path, word: RecordReason, most: &str) {
        let why = format!("it is not in a git repository and holds {most}");
        self.leave(folder, Why::new(word, why));
    }

    fn look_at(
        &mut self,
        mut candidates: Vec<Candidate>,
        git: Option<(&Repository, &Index, Option<Seen>)>,
    ) {
        candidates.retain(|candidate| {
            !paths::is_temporary(&candidate.path) && !paths::of_store(&candidate.path, self.store)
        });
        let parents = parents(&candidates, &self.stop);
        for candidate in &mut candidates {
            // the index may spell a folder as it was called once: the file has one path
            let at = parent(&candidate.path);
            if let Some(Reached::Respelt(real)) = parents.get(at) {
                let name = &candidate.path[at.len()..];
                candidate.path = [real, name].concat();
            }
        }
        candidates.sort_by(|a, b| a.path.cmp(&b.path).then(b.tracked.cmp(&a.tracked)));
        candidates.dedup_by(|next, first| next.path == first.path);
        let (before, limits, objects) = (self.before, self.limits, self.objects);
        let (budget, more, stop) = (&self.budget, self.more, &*self.stop);
        let first = each(&candidates, |candidate| {
            // (the scan is given up: what is said here is thrown away)
            if stop.now() {
                return First::Absent;
            }
            let parent = parent(&candidate.path);
            // What lies behind a link that took a folder's place is not the workspace's, nor what a
            // crafted index names above its top with `..`, which git lists.
            if matches!(parents.get(parent), Some(Reached::ThroughLink)) {
                return First::Absent;
            }
            first_look(&candidate.path, before, limits, objects, more)
        });

        // A tracked file whose object holds its bytes needs no copy. Asking git costs a few
        // commands, whatever the number of files: a few files are read instead.
        let reads = candidates
            .iter()
            .zip(&first)
            .filter(|(candidate, first)| candidate.tracked && matches!(first, First::Read(_)))
            .count();
        let lengths: HashMap<&[u8], u64> = if reads > 200 {
            candidates
                .iter()
                .zip(&first)
                .filter_map(|(candidate, first)| match first {
                    First::Read(seen) => Some((candidate.name.as_slice(), seen.len)),
                    _ => None,
                })
                .collect()
        } else {
            HashMap::new()
        };
        let clean: HashSet<&[u8]> = match git.filter(|_| reads > 200) {
            Some((repo, index, stamp)) => {
                let clean = git::unconverted(repo, index, &|name| lengths.get(name).copied());
                // git compared the files with the index as it is by now
                clean
                    .ok()
                    .filter(|_| stamp.is_some() && repo.index_stamp() == stamp)
                    .unwrap_or_default()
            }
            None => HashSet::new(),
        };
        let pairs: Vec<(&Candidate, First)> = candidates.iter().zip(first).collect();
        let entries = each(&pairs, |(candidate, first)| {
            if stop.now() {
                return None;
            }
            let path = paths::from_stored(&candidate.path);
            let seen = match first {
                First::Absent => return None,
                First::Known(entry) | First::Whole(entry) => return Some(entry.clone()),
                First::Read(seen) => seen,
            };
            if clean.contains(candidate.name.as_slice())
                && seen.git_knows()
                && !paths::holds_credentials(&candidate.path)
                && seen.len <= limits.file_bytes
            {
                // git looked after the first look: the file is the one both saw
                let there = Seen::at(&path).is_ok_and(|(_, there)| seen.is(&there));
                if let (Some((_, index, _)), true) = (git, there) {
                    return Some(Entry {
                        state: State::File {
                            id: ContentId::Git(index[&candidate.name].id.clone()),
                            size: seen.len,
                            mode: seen.mode,
                            uncopied: None,
                        },
                        seen: Some(*seen),
                        again: seen.too_recent(),
                        old: false,
                    });
                }
            }
            if paths::holds_credentials(&candidate.path) || budget.allows(seen) {
                return entry_of(&path, limits, objects);
            }
            match before.get(&candidate.path) {
                // to be read again for being so new: later then
                Some(entry) if entry.seen == Some(*seen) => Some(Entry {
                    old: entry.again || !seen.proves(),
                    ..entry.clone()
                }),
                _ => Some(Entry {
                    state: unread(*seen, TOO_SLOW),
                    seen: Some(*seen),
                    again: false,
                    old: false,
                }),
            }
        });
        for ((candidate, _), entry) in pairs.iter().zip(entries) {
            if let Some(entry) = entry {
                self.scan.view.insert(candidate.path.clone(), entry);
            }
        }
    }

    /// What was listed before and is not now: a file no longer tracked, or ignored from now on,
    /// is still there.
    fn rest(&mut self) {
        let missing: Vec<Candidate> = self
            .before
            .keys()
            .filter(|path| {
                !self.scan.view.contains_key(*path)
                    && !self
                        .left
                        .iter()
                        .any(|folder| paths::relative(path, folder).is_some())
            })
            .map(|path| Candidate {
                path: path.clone(),
                name: Vec::new(),
                tracked: false,
            })
            .collect();
        self.look_at(missing, None);
    }
}

/// What changes when the ignore file does. Where its file system proves nothing, that is what it
/// holds.
pub(super) fn rule_of(file: &Path) -> String {
    let seen = match Seen::through(file) {
        Ok(seen) if seen.proves() => return format!("{seen:?}"),
        Ok(seen) => seen,
        Err(_) => return "none".into(),
    };
    // a rule nobody can compare is asked for again: no more of it is read than is compared
    if seen.len > PIECE as u64 {
        return unlike_any();
    }
    // opened without a wait and only as a regular file: an ignore file may be a pipe, or a link to a device
    let mut bytes = Vec::new();
    let read = ish_data_plane::folder_file::open_regular(file)
        .ok()
        .and_then(|file| file.take(PIECE as u64 + 1).read_to_end(&mut bytes).ok());
    match read {
        Some(_) if bytes.len() <= PIECE => hash(&bytes),
        _ => unlike_any(),
    }
}

/// Stands for rules nobody can compare.
fn unlike_any() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// What the index of a repository holds, by name.
type Index = BTreeMap<Vec<u8>, git::Staged>;

/// The files besides `.gitignore` that decide what git ignores.
fn ignore_files(repo: &Repository) -> Vec<PathBuf> {
    let mut files = vec![repo.exclude.clone()];
    if let Some(git) = repo.exclude.parent().and_then(Path::parent) {
        files.push(git.join("config"));
    }
    let folder = |name: &str| {
        let value = std::env::var_os(name).filter(|value| !value.is_empty());
        value.map(PathBuf::from)
    };
    let home = folder("HOME").or_else(|| folder("USERPROFILE"));
    #[cfg(test)]
    let home = Some(super::hooks::home(&repo.top)).or(home);
    if let Some(home) = home {
        files.push(home.join(".gitconfig"));
        files.push(home.join(".config/git/config"));
        files.push(home.join(".config/git/ignore"));
    }
    if let Some(config) = folder("XDG_CONFIG_HOME") {
        files.push(config.join("git/config"));
        files.push(config.join("git/ignore"));
    }
    files.extend(folder("GIT_CONFIG_GLOBAL").map(|file| repo.top.join(file)));
    files
}

fn parent(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    &path[..end]
}

/// How each folder that holds a candidate is reached.
fn parents(candidates: &[Candidate], stop: &Stop) -> HashMap<Vec<u8>, Reached> {
    let mut parents: HashMap<Vec<u8>, Reached> = HashMap::new();
    for candidate in candidates {
        if stop.now() {
            break;
        }
        let folder = parent(&candidate.path);
        if !parents.contains_key(folder) {
            parents.insert(folder.to_vec(), paths::reached(&paths::from_stored(folder)));
        }
    }
    parents
}

fn entry_of(path: &Path, limits: &Limits, objects: &Objects) -> Option<Entry> {
    let (state, seen) = look(path, limits, objects, Keep::Yes);
    (state != State::Absent).then(|| Entry {
        again: seen.is_some_and(|seen| seen.too_recent()),
        old: false,
        state,
        seen,
    })
}

fn first_look(path: &[u8], before: &View, limits: &Limits, objects: &Objects, more: bool) -> First {
    let at = paths::from_stored(path);
    match Seen::at(&at) {
        Ok((Kind::File, seen)) => {
            match before.get(path) {
                Some(entry) if entry.seen.is_some_and(|then| then.is(&seen)) => {
                    let known = match entry.state.uncopied() {
                        // read by the scan before a command: after it the bytes would have
                        // nothing to be compared with
                        Some(why) if *why == TOO_SLOW => !more,
                        // copied once there is space
                        Some(why) if *why == DISK_FULL => false,
                        _ => !entry.again,
                    };
                    if known {
                        First::Known(entry.clone())
                    } else {
                        First::Read(seen)
                    }
                }
                _ => First::Read(seen),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => First::Absent,
        // a folder in a listed file's place holds files of its own, which are listed if they are
        // anyone's
        Ok((Kind::Folder, _)) => First::Absent,
        _ => entry_of(&at, limits, objects).map_or(First::Absent, First::Whole),
    }
}

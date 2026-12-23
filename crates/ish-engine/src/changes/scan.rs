//! What the workspace holds: one file looked at, and all of its folders listed.
//!
//! In a git repository the files are those git tracks and those it does not ignore; in a folder
//! without git, all of them but dependency and cache folders, up to a limit. A repository inside
//! another (a submodule or not) is listed as a repository of its own. A file that looks as it did
//! when it was last read is not read again.

use super::git::{self, Repository};
use super::objects::{hash, Objects, DISK_FULL, PIECE};
use super::paths::Reached;
use super::spot::{Kind, Spot};
use super::{paths, ContentId, Limits, State};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The most repositories one scan lists.
const MOST_REPOSITORIES: usize = 64;
/// How long ago a file must have been written for its time to tell the next write from it.
const SETTLED_AFTER: Duration = Duration::from_secs(3);
/// Dependency and cache folders a folder without git (and so without ignore rules) is watched
/// without. One with a `CACHEDIR.TAG` file is left out as well.
const UNWATCHED: &[&str] = &["node_modules", ".venv", "venv", "__pycache__"];

fn nanos(time: std::io::Result<SystemTime>) -> i64 {
    time.ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

/// What tells that a file is still the one that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Seen {
    len: u64,
    modified: i64,
    /// Unix: the file's number and its change time, which no program can set back. Elsewhere 0
    /// and the creation time, which a file moved into its place brings along.
    number: u64,
    changed: i64,
    mode: u32,
}

impl Seen {
    pub(crate) fn of(found: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let (number, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                found.ino(),
                found
                    .ctime()
                    .saturating_mul(1_000_000_000)
                    .saturating_add(found.ctime_nsec()),
            )
        };
        #[cfg(not(unix))]
        let (number, changed) = (0, nanos(found.created()));
        Self {
            len: found.len(),
            modified: nanos(found.modified()),
            number,
            changed,
            mode: mode_of(found),
        }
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

    fn stamp(&self) -> String {
        format!("{}-{}-{}", self.len, self.modified, self.number)
    }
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

/// Why a file has no copy when a scan's time or space was used up before it.
pub(crate) const TOO_SLOW: &str =
    "copying the workspace before the command took too long, and this file was not reached";

/// What one reading of a file found.
struct Read {
    seen: Seen,
    name: String,
    size: u64,
    uncopied: Option<String>,
}

/// One reading of the file, piece by piece: its bytes are named and copied on the way. `None`
/// when it changed meanwhile.
fn read_once(spot: &Spot, objects: &Objects, keep: Keep) -> std::io::Result<Option<Read>> {
    use std::io::Read as _;
    let mut file = spot.open()?;
    let before = Seen::of(&file.metadata()?);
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
    let after = Seen::of(&file.metadata()?);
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
fn unread(seen: Seen, why: String) -> State {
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
    let other = |what: String| (State::Other(what), None);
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
        Err(error) => return other(format!("it cannot be looked at: {error}")),
    };
    match kind {
        Kind::File => {}
        Kind::Folder => return other("a folder".into()),
        Kind::Other => return other("neither a file, a folder nor a link".into()),
        Kind::Link(folder) => {
            return match spot.read_link() {
                Ok(target) => match paths::stored(&target) {
                    Some(target) => (State::Link { target, folder }, None),
                    None => other("a link whose target is not valid text".into()),
                },
                Err(error) => other(format!("a link that cannot be read: {error}")),
            };
        }
    }
    if paths::stored(&spot.path).is_some_and(|path| paths::holds_credentials(&path)) {
        return (unread(seen, paths::CREDENTIALS.into()), Some(seen));
    }
    if seen.len > limits.file_bytes {
        let why = format!("larger than {} MiB", limits.file_bytes / (1024 * 1024));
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
                let why = format!("it cannot be read: {error}");
                return (unread(seen, why), Some(seen));
            }
        }
    }
    let why = "it kept changing while it was read".into();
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
    /// Whether a file of `size` bytes is still read.
    fn allows(&self, size: u64) -> bool {
        let size = size.min(self.limits.file_bytes);
        let allowed = self.began.elapsed() <= self.limits.scan_time
            && self.bytes.fetch_add(size, Ordering::Relaxed) + size <= self.limits.scan_bytes;
        if !allowed {
            self.objects.slow();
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
        ) => why == TOO_SLOW && *stamp == seen.stamp() && *mode == seen.mode,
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
    pub(crate) unwatched: Vec<(Vec<u8>, String)>,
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
    /// The store folder, whose files are not the workspace's.
    store: &'a [u8],
    scan: Scan,
    rules: BTreeSet<String>,
    repositories: usize,
    budget: Budget<'a>,
    /// Files an earlier scan had no time for are read now.
    more: bool,
    /// The folders given up on: what was known of them stays as it was.
    left: Vec<Vec<u8>>,
}

/// Lists `folders` (canonical, none inside another). `before` is what the last scan found.
/// `more`: files that scan had no time to copy are copied now, as far as the time goes.
pub(crate) fn scan(
    folders: &[PathBuf],
    before: &View,
    limits: &Limits,
    objects: &Objects,
    store: &[u8],
    more: bool,
) -> Scan {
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
    };
    for folder in folders {
        if !folder.is_dir() {
            scanner.leave(folder, "the folder is not there".into());
            continue;
        }
        match git::repository(folder) {
            Some(repository) => scanner.repository(repository, folder),
            None => scanner.plain(folder),
        }
    }
    scanner.rest();
    for (path, entry) in &scanner.scan.view {
        if path.ends_with(b"/.gitignore") {
            let rule = match &entry.state {
                // the same bytes may be named by their git object or by their hash
                State::File { size, .. } => format!("{size} {:?}", entry.seen),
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
    scanner.scan
}

/// Runs `work` for each item on a few threads, in order.
fn each<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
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
    pub(crate) fn old(&self, path: &[u8]) -> Option<&'static str> {
        let within = |(folder, _): &(Vec<u8>, String)| paths::relative(path, folder).is_some();
        if self.unwatched.iter().any(within) {
            Some("the folder was not watched when the command began")
        } else if self.view.get(path).is_some_and(|entry| entry.old) {
            Some("there was no time to read the file before the command began")
        } else {
            None
        }
    }
}

impl Scanner<'_> {
    /// `folder` is not watched: what was known of it stays, so that nothing in it is taken for
    /// changed.
    fn leave(&mut self, folder: &Path, why: String) {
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
        #[cfg(test)]
        {
            repo.limit = super::hooks::GIT_LIMIT.get();
        }
        self.repositories += 1;
        if self.repositories > MOST_REPOSITORIES {
            self.leave(
                folder,
                format!("more than {MOST_REPOSITORIES} repositories in the workspace"),
            );
            return;
        }
        let Some(top) = paths::stored(&repo.top) else {
            self.leave(folder, "its path is not valid text".into());
            return;
        };
        // four questions that do not depend on each other
        let (index, untracked, head, excludes) = std::thread::scope(|scope| {
            let excludes = scope.spawn(|| git::excludes_file(&repo, ignore_files(&repo)));
            let untracked = scope.spawn(|| git::untracked(&repo));
            let head = scope.spawn(|| git::head(&repo.top));
            let index = git::staged(&repo);
            (index, untracked.join(), head.join(), excludes.join())
        });
        let untracked = untracked.unwrap_or_else(|_| Err("git ls-files could not be run".into()));
        let ((index, index_name), untracked) = match (index, untracked) {
            (Ok(index), Ok(untracked)) => (index, untracked),
            (Err(error), _) | (_, Err(error)) => {
                self.leave(folder, error);
                return;
            }
        };
        self.rules.insert(paths::shown(&top));
        let excludes = excludes.unwrap_or_default();
        for file in ignore_files(&repo).into_iter().chain(excludes) {
            let seen = std::fs::metadata(&file).ok().map(|found| Seen::of(&found));
            self.rules.insert(format!("{} {seen:?}", file.display()));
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
        self.look_at(candidates, Some((&repo, &index)));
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
            None => self.leave(folder, "git cannot use the repository in it".into()),
        }
    }

    /// A folder without git.
    fn plain(&mut self, folder: &Path) {
        let mut candidates = Vec::new();
        let mut nested = Vec::new();
        let mut unwatched = Vec::new();
        let mut bytes = 0u64;
        let mut todo = vec![folder.to_path_buf()];
        while let Some(next) = todo.pop() {
            let entries = match std::fs::read_dir(&next) {
                Ok(entries) => entries,
                Err(error) => {
                    unwatched.push((next, format!("the folder cannot be read: {error}")));
                    continue;
                }
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    let name = entry.file_name();
                    let own = paths::stored(&path).is_some_and(|path| path == self.store);
                    if own || name.eq_ignore_ascii_case(".git") {
                        continue;
                    }
                    if UNWATCHED.iter().any(|skipped| name == *skipped)
                        || path.join("CACHEDIR.TAG").is_file()
                    {
                        unwatched.push((path, "a dependency or cache folder".into()));
                    } else if path.join(".git").exists() {
                        nested.push(path);
                    } else {
                        todo.push(path);
                    }
                    continue;
                }
                let Some(stored) = paths::stored(&path) else {
                    unwatched.push((path, "its name is not valid text".into()));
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
                let why = if candidates.len() > self.limits.plain_files {
                    format!("{} files", self.limits.plain_files)
                } else if bytes > self.limits.plain_bytes {
                    format!("{} MiB", self.limits.plain_bytes / (1024 * 1024))
                } else {
                    continue;
                };
                self.leave(
                    folder,
                    format!("it is not in a git repository and holds more than {why}"),
                );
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

    fn look_at(
        &mut self,
        mut candidates: Vec<Candidate>,
        git: Option<(&Repository, &BTreeMap<Vec<u8>, git::Staged>)>,
    ) {
        candidates.retain(|candidate| {
            !paths::is_temporary(&candidate.path)
                && paths::relative(&candidate.path, self.store).is_none()
        });
        let parents = parents(&candidates);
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
        let (budget, more) = (&self.budget, self.more);
        let first = each(&candidates, |candidate| {
            let parent = parent(&candidate.path);
            // What lies behind a link that took a folder's place is not the workspace's.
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
            Some((repo, index)) => {
                git::unconverted(repo, index, &|name| lengths.get(name).copied())
                    .unwrap_or_default()
            }
            None => HashSet::new(),
        };
        let pairs: Vec<(&Candidate, First)> = candidates.iter().zip(first).collect();
        let entries = each(&pairs, |(candidate, first)| {
            let path = paths::from_stored(&candidate.path);
            let seen = match first {
                First::Absent => return None,
                First::Known(entry) | First::Whole(entry) => return Some(entry.clone()),
                First::Read(seen) => seen,
            };
            if clean.contains(candidate.name.as_slice())
                && !paths::holds_credentials(&candidate.path)
                && seen.len <= limits.file_bytes
            {
                // git looked after the first look: the file is the one both saw
                let there = std::fs::symlink_metadata(&path).ok().map(|f| Seen::of(&f));
                if let (Some((_, index)), true) = (git, there == Some(*seen)) {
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
            if paths::holds_credentials(&candidate.path) || budget.allows(seen.len) {
                return entry_of(&path, limits, objects);
            }
            match before.get(&candidate.path) {
                // to be read again for being so new: later then
                Some(entry) if entry.seen == Some(*seen) => Some(Entry {
                    old: entry.again,
                    ..entry.clone()
                }),
                _ => Some(Entry {
                    state: unread(*seen, TOO_SLOW.into()),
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

/// The files besides `.gitignore` that decide what git ignores.
fn ignore_files(repo: &Repository) -> Vec<PathBuf> {
    let mut files = vec![repo.exclude.clone()];
    if let Some(git) = repo.exclude.parent().and_then(Path::parent) {
        files.push(git.join("config"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if let Some(home) = home.map(PathBuf::from) {
        files.push(home.join(".gitconfig"));
        files.push(home.join(".config/git/config"));
        files.push(home.join(".config/git/ignore"));
    }
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        files.push(config.join("git/config"));
        files.push(config.join("git/ignore"));
    }
    files.extend(std::env::var_os("GIT_CONFIG_GLOBAL").map(|file| repo.top.join(file)));
    files
}

fn parent(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    &path[..end]
}

/// How each folder that holds a candidate is reached.
fn parents(candidates: &[Candidate]) -> HashMap<Vec<u8>, Reached> {
    let mut parents: HashMap<Vec<u8>, Reached> = HashMap::new();
    for candidate in candidates {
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
    match std::fs::symlink_metadata(&at) {
        Ok(found) if found.is_file() => {
            let seen = Seen::of(&found);
            match before.get(path) {
                Some(entry) if entry.seen == Some(seen) => {
                    let known = match entry.state.uncopied() {
                        // read by the scan before a command: after it the bytes would have
                        // nothing to be compared with
                        Some(TOO_SLOW) => !more,
                        // copied once there is space
                        Some(DISK_FULL) => false,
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
        Ok(found) if found.is_dir() => First::Absent,
        _ => entry_of(&at, limits, objects).map_or(First::Absent, First::Whole),
    }
}

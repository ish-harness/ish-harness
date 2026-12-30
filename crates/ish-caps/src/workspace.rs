//! The folders a session works in: the one it started in and the extra ones it was given.
//!
//! Every check of a path against "the workspace" (file tools, permission rules, folder trust, checkpoints, the list
//! of changed files) asks this one type, so all of them agree on what is inside, and on which folder a path belongs
//! to. A path is judged by where an open or a create of it would land: links and `..` are resolved first, on the
//! file system as it is at the time of the question.

use crate::os_sandbox::{link_to_network_path, network_or_device_path};
use ish_data_plane::paths::{
    canonicalize, resolve_through_links, simplify_windows_verbatim_path, strip_canonical_prefix,
};
use std::path::{Component, Path, PathBuf};

/// The most folders one session holds, the first included.
pub const MAX_FOLDERS: usize = 32;

/// What tells one folder from another at the same path. Two folders have the same identity only when the path was
/// never given to another folder in between (as far as the file system tells).
///
/// The device number is left out: it may differ after a restart of the machine.
///
/// It is weak where the file system keeps no creation time (`created_ns` is 0): an inode is given again soon after its
/// folder is removed, so a new folder at the same path may pass for the old one. What the folder is trusted with is
/// bound to its content besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FolderIdentity {
    /// The inode (Unix); 0 where the standard library names none.
    pub file_id: u64,
    /// When the folder was made, in nanoseconds since 1970; 0 when the file system does not say.
    pub created_ns: u64,
}

impl FolderIdentity {
    /// The identity of the folder at `path` (links followed).
    pub fn of(path: &Path) -> std::io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "not a folder",
            ));
        }
        #[cfg(unix)]
        let file_id = std::os::unix::fs::MetadataExt::ino(&metadata);
        #[cfg(not(unix))]
        let file_id = 0;
        let created_ns = metadata
            .created()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|since| u64::try_from(since.as_nanos()).ok())
            .unwrap_or(0);
        Ok(Self {
            file_id,
            created_ns,
        })
    }
}

/// One folder of a [`FolderSet`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    path: PathBuf,
    identity: FolderIdentity,
}

impl Folder {
    /// Opens the folder at `path`: it must exist, be a folder and not be a file system's root.
    pub fn open(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        if !path.is_absolute() {
            return Err(format!("a folder must be an absolute path, not '{shown}'"));
        }
        // `\\?\C:\work`, as programs that resolve a path pass it on, is the folder `C:\work`.
        let path = &simplify_windows_verbatim_path(path.to_path_buf());
        if cfg!(windows) && network_or_device_path(&path.to_string_lossy(), path).is_some() {
            return Err(format!("'{shown}' is a device path, not a folder"));
        }
        let canonical = canonicalize(path).map_err(|e| format!("folder '{shown}': {e}"))?;
        let identity =
            FolderIdentity::of(&canonical).map_err(|e| format!("folder '{shown}': {e}"))?;
        if canonical.parent().is_none() {
            return Err(format!(
                "'{shown}' is the root of a file system; name the folder to work in"
            ));
        }
        Ok(Self {
            path: canonical,
            identity,
        })
    }

    /// The folder's own path: absolute, no link in it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn identity(&self) -> FolderIdentity {
        self.identity
    }

    /// Whether the folder still is where it was: not removed, moved away, replaced by another folder or by a link.
    pub fn in_place(&self) -> bool {
        canonicalize(&self.path).is_ok_and(|now| now == self.path)
            && FolderIdentity::of(&self.path).is_ok_and(|now| now == self.identity)
    }
}

/// Where a path lies in a [`FolderSet`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located<'a> {
    /// The folder the path belongs to: of nested folders, the innermost.
    pub folder: &'a Folder,
    /// The path itself, links and `..` resolved.
    pub path: PathBuf,
    /// The path from the folder; `.` for the folder itself.
    pub relative: PathBuf,
}

/// `name` as a file system may compare it: without letter case, characters it leaves out or folds, dots and spaces at
/// the end and a stream after a colon.
fn folded(name: &std::ffi::OsStr) -> String {
    let name = name.to_string_lossy();
    let folded: String = name
        .chars()
        .filter(|character| !crate::command_rule::hidden(*character))
        .flat_map(char::to_lowercase)
        // The long s is an `s` to file systems that ignore case.
        .map(|character| {
            if character == '\u{17f}' {
                's'
            } else {
                character
            }
        })
        .collect();
    let folded = folded.split(':').next().unwrap_or_default();
    folded.trim_end_matches(['.', ' ']).to_string()
}

/// Whether the last part of `path` is a `.git` or an `.ish`, also by its short name on Windows, or the user's own
/// settings of git (`.gitconfig`, `.config/git/config`), which are in the workspace when it is the home folder.
fn is_ruling(path: &Path) -> bool {
    let mut parts = path.components().rev().map(|part| folded(part.as_os_str()));
    let last = parts.next().unwrap_or_default();
    let short = |start: &str| {
        last.strip_prefix(start)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    matches!(last.as_str(), ".git" | ".ish" | ".gitconfig")
        || short("git~")
        || short("ish~")
        || last == "config"
            && parts.next().as_deref() == Some("git")
            && parts.next().as_deref() == Some(".config")
}

/// Whether what is written at `path` (absolute, resolved) decides what git, ish, a hook or an MCP server runs: anything
/// under a `.git` or an `.ish`, also when a folder of the session lies in one, git's settings of the user, and the
/// files `programs` that hooks and servers are started from.
fn rules_what_runs(path: &Path, programs: &[PathBuf]) -> bool {
    path.ancestors().any(is_ruling)
        || programs.iter().any(|program| {
            program == path || is_missing(program) && in_letters(program) == in_letters(path)
        })
}

/// Whether nothing is there now: the file system cannot say then under which other names it would be found.
fn is_missing(program: &Path) -> bool {
    std::fs::symlink_metadata(program).is_err()
}

/// Whether `path` (resolved) is `own` or lies in it. On macOS and Windows a folder that is not there is meant by its
/// name in any case, too: made under another one, it is the same folder.
pub(crate) fn lies_in_own(path: &Path, own: &Path) -> bool {
    strip_canonical_prefix(path, own).is_some()
        || cfg!(any(target_os = "macos", windows))
            && is_missing(own)
            && in_letters(path).starts_with(in_letters(own))
}

/// The path without what a file system may ignore in a name.
fn in_letters(path: &Path) -> PathBuf {
    path.components()
        .map(|part| match part {
            Component::Normal(name) => folded(name).into(),
            other => other.as_os_str().to_os_string(),
        })
        .collect()
}

/// Whether `path` is the program or a folder that holds it, or would: a folder `Tools` made while `tools` is away takes
/// its place on a file system that ignores case.
fn holds_the_program(path: &Path, program: &Path) -> bool {
    program.starts_with(path)
        || is_missing(program) && in_letters(program).starts_with(in_letters(path))
}

/// What goes with a file or folder that is removed, moved away or replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Removal {
    Harmless,
    /// It could not be looked through: it holds too many entries, or a folder that cannot be read. It counts as one
    /// that takes something along.
    Unseen,
    /// Something that is run later ([`Located::runs_later`]), or a folder that holds it.
    RunsLater,
}

impl Located<'_> {
    /// Whether what is written there is run later, or decides what is: no rule allows such a write.
    pub fn runs_later(&self, programs: &[PathBuf]) -> bool {
        rules_what_runs(&self.path, programs)
    }
}

/// How many entries of a folder are looked at.
const MAX_ENTRIES_LOOKED_AT: usize = 50_000;

/// Whether the folder holds a `.git`, an `.ish` or git's settings of the user at any depth, as far as `left` entries
/// tell.
fn holds_a_ruling_folder(folder: &Path, mut left: usize) -> Removal {
    let mut found = Removal::Harmless;
    let mut folders = vec![folder.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            found = Removal::Unseen;
            continue;
        };
        for entry in entries {
            if left == 0 {
                return Removal::Unseen;
            }
            left -= 1;
            let Ok(entry) = entry else {
                found = Removal::Unseen;
                continue;
            };
            if is_ruling(&entry.path()) {
                return Removal::RunsLater;
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                Ok(_) => {}
                Err(_) => found = Removal::Unseen,
            }
        }
    }
    found
}

/// The folders of a session. The first one is the session's `cwd`: relative paths start there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderSet {
    folders: Vec<Folder>,
    excluded: Vec<PathBuf>,
    /// The set is only looked at: nothing runs or writes in it, and the process registers none of its folders.
    looked_at: bool,
}

impl FolderSet {
    /// The set of `cwd` alone, for a session that runs or writes in it: no program ish starts for itself is taken
    /// from its folders any more ([`crate::own_program`]).
    pub fn new(cwd: &Path) -> Result<Self, String> {
        Self::of(cwd, false)
    }

    /// [`Self::new`] to tell what a session would have, such as a stored one: nothing is registered, also for a
    /// folder added later.
    pub fn looked_at(cwd: &Path) -> Result<Self, String> {
        Self::of(cwd, true)
    }

    fn of(cwd: &Path, looked_at: bool) -> Result<Self, String> {
        let set = Self {
            folders: vec![Folder::open(cwd)?],
            excluded: Vec::new(),
            looked_at,
        };
        set.register();
        Ok(set)
    }

    /// Says again that commands write in the folders, unless the set is only looked at.
    pub fn register(&self) {
        if !self.looked_at {
            for folder in &self.folders {
                crate::own_program::commands_write_in(&folder.path);
            }
        }
    }

    /// Adds a folder. `Ok(false)`: it is in the set already, under this or another name.
    ///
    /// A folder inside another one of the set is kept beside it: it has its own settings file and needs its own
    /// trust, and stays in the set when the outer one is removed.
    pub fn add(&mut self, path: &Path) -> Result<bool, String> {
        self.add_opened(Folder::open(path)?)
    }

    /// [`Self::add`] of a folder that was opened before.
    pub fn add_opened(&mut self, folder: Folder) -> Result<bool, String> {
        if !self.looked_at {
            crate::own_program::commands_write_in(&folder.path);
        }
        if let Some(known) = self.folders.iter_mut().find(|f| f.path == folder.path) {
            // Asked for again after it was replaced: the folder now there is the one that is meant.
            let same = known.identity == folder.identity;
            *known = folder;
            return Ok(!same);
        }
        if self.folders.len() >= MAX_FOLDERS {
            return Err(format!("a session has at most {MAX_FOLDERS} folders"));
        }
        self.folders.push(folder);
        Ok(true)
    }

    /// Takes an extra folder out, also one that no longer exists. `Ok(false)`: it is not in the set. The first
    /// folder stays.
    pub fn remove(&mut self, path: &Path) -> Result<bool, String> {
        let resolved = canonicalize(path).unwrap_or_else(|_| resolve_through_links(path));
        // By the name it was added under when the path now leads elsewhere.
        let place = [resolved.as_path(), path]
            .iter()
            .find_map(|wanted| self.folders.iter().position(|f| f.path == **wanted));
        match place {
            Some(0) => Err(format!(
                "'{}' is the session's working folder; it cannot be removed",
                path.display()
            )),
            Some(at) => {
                self.folders.remove(at);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Takes a folder or file of ish's own (settings, credentials, session store, outputs of other sessions) out of
    /// every folder of the set, now and later: nothing in it is located any more, for reading or writing.
    pub fn exclude(&mut self, path: &Path) {
        let path = canonicalize(path).unwrap_or_else(|_| resolve_through_links(path));
        if !self.excluded.contains(&path) {
            self.excluded.push(path);
        }
    }

    /// The excluded paths that lie in a folder of the set (or hold one).
    pub fn excluded(&self) -> impl Iterator<Item = &Path> {
        self.excluded
            .iter()
            .filter(|path| {
                self.folders.iter().any(|folder| {
                    strip_canonical_prefix(path, &folder.path).is_some()
                        || strip_canonical_prefix(&folder.path, path).is_some()
                })
            })
            .map(PathBuf::as_path)
    }

    /// Whether `path` (resolved) is excluded.
    pub fn excludes(&self, path: &Path) -> bool {
        self.excluded.iter().any(|own| lies_in_own(path, own))
    }

    /// The session's working folder.
    pub fn cwd(&self) -> &Folder {
        &self.folders[0]
    }

    /// Every folder, the working folder first.
    pub fn iter(&self) -> impl Iterator<Item = &Folder> {
        self.folders.iter()
    }

    /// The path `name` stands for (relative to the working folder), links and `..` resolved, and the folder of the
    /// set it lies in. An error names the reason: outside every folder, or in one that is no longer in place.
    pub fn locate(&self, name: &str) -> Result<Located<'_>, String> {
        self.locate_from(self.cwd().path(), name)
    }

    /// [`Self::locate`] for a name that starts in `base`, an absolute path.
    pub fn locate_from(&self, base: &Path, name: &str) -> Result<Located<'_>, String> {
        let path = self.resolve(base, name)?;
        if self.excludes(&path) {
            return Err(format!("'{name}' is one of ish's own files"));
        }
        let found = self
            .folders
            .iter()
            .filter_map(|folder| {
                strip_canonical_prefix(&path, &folder.path)
                    .map(|relative| (folder, relative.to_path_buf()))
            })
            .max_by_key(|(folder, _)| folder.path.components().count());
        let Some((folder, relative)) = found else {
            return Err(format!("'{name}' is outside the session's folders"));
        };
        if !folder.in_place() {
            return Err(format!(
                "the folder '{}' was removed or replaced since the session was given it",
                folder.path.display()
            ));
        }
        let relative = if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative
        };
        Ok(Located {
            folder,
            path,
            relative,
        })
    }

    /// The absolute path `name` stands for from `base`, links and `..` resolved, wherever it lies.
    pub fn resolve(&self, base: &Path, name: &str) -> Result<PathBuf, String> {
        if name.trim().is_empty() || name.contains('\0') {
            return Err("the path is empty or holds a NUL".into());
        }
        // Before anything is looked up: on Windows a look at a network path contacts the server it names.
        if cfg!(windows)
            && (network_or_device_path(name, self.cwd().path()).is_some()
                || crate::file_tools::names_device(name))
        {
            return Err(format!("'{name}' is a network or device path"));
        }
        crate::file_tools::refuse_drive_relative(name)?;
        let joined = base.join(name);
        if cfg!(windows) && link_to_network_path(&joined, self.cwd().path()).is_some() {
            return Err(format!(
                "'{name}' leads through a link to a network or device path"
            ));
        }
        let path = ish_data_plane::paths::opened_path(base, name);
        // A `..` still in it could not be resolved: where it leads is not known.
        if path.components().any(|part| part == Component::ParentDir) {
            return Err(format!("'{name}' could not be resolved"));
        }
        Ok(path)
    }

    /// Whether `path` (absolute) lies in a folder of the set, as it is written or where it leads.
    pub fn holds(&self, path: &Path) -> bool {
        let real = canonicalize(path).unwrap_or_else(|_| resolve_through_links(path));
        // What is written with a `..` need not lie where it starts.
        let written = !path.components().any(|part| part == Component::ParentDir);
        self.folders.iter().any(|folder| {
            let inside = |path: &Path| strip_canonical_prefix(path, &folder.path).is_some();
            inside(&real) || written && inside(path)
        })
    }

    /// The paths that go when `name`, from `base`, is removed: what it leads to, and the entry itself, which may be a link.
    pub fn removed(&self, base: &Path, name: &str) -> Result<Vec<PathBuf>, String> {
        let mut paths = vec![self.resolve(base, name)?];
        let joined = base.join(name);
        if let (Some(parent), Some(Component::Normal(last))) =
            (joined.parent(), joined.components().next_back())
        {
            let entry = self.resolve(parent, ".")?.join(last);
            if !paths.contains(&entry) {
                paths.push(entry);
            }
        }
        Ok(paths)
    }

    /// What removing, moving away or replacing `name`, from `base`, takes along.
    pub fn removal(&self, base: &Path, name: &str, programs: &[PathBuf]) -> Removal {
        let Ok(paths) = self.removed(base, name) else {
            return Removal::RunsLater;
        };
        let one = |path: &PathBuf| {
            if rules_what_runs(path, programs)
                || programs
                    .iter()
                    .any(|program| holds_the_program(path, program))
            {
                Removal::RunsLater
            } else if std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_dir()) {
                holds_a_ruling_folder(path, MAX_ENTRIES_LOOKED_AT)
            } else {
                Removal::Harmless
            }
        };
        paths.iter().map(one).max().unwrap_or(Removal::Harmless)
    }

    /// Whether [`Self::removal`] is not harmless.
    pub fn removal_runs_later(&self, base: &Path, name: &str, programs: &[PathBuf]) -> bool {
        self.removal(base, name, programs) != Removal::Harmless
    }

    /// Whether [`Self::locate_from`] finds a folder.
    pub fn contains_from(&self, base: &Path, name: &str) -> bool {
        self.locate_from(base, name).is_ok()
    }

    /// The folders that are no longer in place.
    pub fn missing(&self) -> Vec<&Folder> {
        self.folders.iter().filter(|f| !f.in_place()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    /// `main/src/a.rs`, `extra/b.rs`, `outside/secret`.
    fn tree() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        for (folder, file) in [
            ("main/src", "a.rs"),
            ("extra", "b.rs"),
            ("outside", "secret"),
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join(file), "x").unwrap();
        }
        Tree { _dir: dir, root }
    }

    fn set(root: &Path, extra: &[&str]) -> FolderSet {
        let mut set = FolderSet::new(&root.join("main")).unwrap();
        for folder in extra {
            assert!(set.add(&root.join(folder)).unwrap());
        }
        set
    }

    #[cfg(unix)]
    fn link(target: &Path, at: &Path) {
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    #[test]
    fn a_set_that_is_looked_at_registers_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (first, added) = (dir.path().join("first"), dir.path().join("added"));
        for folder in [&first, &added] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("program"), "").unwrap();
        }
        let changeable = || {
            [&first, &added]
                .map(|folder| crate::own_program::commands_can_change(&folder.join("program")))
        };
        let mut set = FolderSet::looked_at(&first).unwrap();
        set.add(&added).unwrap();
        set.register();
        assert_eq!(changeable(), [false, false]);
        let mut set = FolderSet::new(&first).unwrap();
        set.add(&added).unwrap();
        assert_eq!(changeable(), [true, true]);
    }

    #[test]
    fn a_path_belongs_to_the_folder_it_lies_in() {
        let t = tree();
        let set = set(&t.root, &["extra"]);
        let a = set.locate("src/a.rs").unwrap();
        assert_eq!(a.folder.path(), t.root.join("main"));
        assert_eq!(a.relative, Path::new("src").join("a.rs"));
        let b = set.locate("../extra/b.rs").unwrap();
        assert_eq!(b.folder.path(), t.root.join("extra"));
        assert_eq!(b.relative, Path::new("b.rs"));
        // A file and folders that do not exist yet, and the folder itself.
        assert!(set.locate("new/deep/file").is_ok());
        assert_eq!(set.locate(".").unwrap().relative, Path::new("."));
        for outside in ["../outside/secret", "..", "../main2/x", "new/../../outside"] {
            assert!(set.locate(outside).is_err(), "{outside}");
        }
        assert!(set
            .locate(&t.root.join("outside/secret").to_string_lossy())
            .is_err());
        assert!(set.locate("").is_err());
        assert!(set.locate("a\0b").is_err());
    }

    /// `/w/main` does not contain `/w/main-other`.
    #[test]
    fn a_name_that_starts_like_a_folder_is_not_in_it() {
        let t = tree();
        std::fs::create_dir(t.root.join("main-other")).unwrap();
        assert!(set(&t.root, &[]).locate("../main-other/x").is_err());
    }

    #[test]
    fn of_nested_folders_the_innermost_owns_the_path() {
        let t = tree();
        let mut set = set(&t.root, &["main/src"]);
        let owner =
            |set: &FolderSet, path: &str| set.locate(path).unwrap().folder.path().to_owned();
        assert_eq!(owner(&set, "src/a.rs"), t.root.join("main/src"));
        assert_eq!(owner(&set, "a"), t.root.join("main"));
        // Without the inner one the outer one covers it again.
        assert!(set.remove(&t.root.join("main/src")).unwrap());
        assert_eq!(owner(&set, "src/a.rs"), t.root.join("main"));
        // A folder around the working folder.
        assert!(set.add(&t.root).unwrap());
        assert_eq!(owner(&set, "src/a.rs"), t.root.join("main"));
        assert_eq!(owner(&set, "../outside/secret"), t.root);
        assert!(set.remove(&t.root).unwrap());
        assert!(set.locate("../outside/secret").is_err());
    }

    #[test]
    fn a_folder_is_added_once_and_the_working_folder_stays() {
        let t = tree();
        let mut set = set(&t.root, &["extra"]);
        assert!(!set.add(&t.root.join("main/../extra")).unwrap());
        assert!(!set.add(&t.root.join("main")).unwrap());
        assert_eq!(set.iter().count(), 2);
        assert!(set.remove(&t.root.join("main")).is_err());
        assert!(!set.remove(&t.root.join("outside")).unwrap());
        for bad in ["relative/folder", ""] {
            assert!(set.add(Path::new(bad)).is_err(), "{bad:?}");
        }
        assert!(set.add(&t.root.join("missing")).is_err());
        assert!(set.add(&t.root.join("extra/b.rs")).is_err());
        let top = t.root.ancestors().last().unwrap();
        assert!(set.add(top).unwrap_err().contains("root of a file system"));
        for n in 0..MAX_FOLDERS {
            let _ = std::fs::create_dir(t.root.join(format!("n{n}")));
        }
        let refused = (0..MAX_FOLDERS)
            .filter(|n| set.add(&t.root.join(format!("n{n}"))).is_err())
            .count();
        assert_eq!((set.iter().count(), refused), (MAX_FOLDERS, 2));
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_before_a_path_is_judged() {
        let t = tree();
        let mut set = set(&t.root, &[]);
        link(&t.root.join("outside"), &t.root.join("main/out"));
        link(&t.root.join("outside/new"), &t.root.join("main/dangling"));
        link(&t.root.join("extra"), &t.root.join("main/ex"));
        link(&t.root.join("main"), &t.root.join("alias"));
        for outside in ["out/secret", "dangling", "out/../secret", "ex/b.rs"] {
            assert!(set.locate(outside).is_err(), "{outside}");
        }
        assert!(set
            .locate(&t.root.join("alias/src/a.rs").to_string_lossy())
            .is_ok());
        // Under its other name it is the same folder.
        assert!(!set.add(&t.root.join("alias")).unwrap());
        // Once `extra` is in the set, the link into it is inside.
        assert!(set.add(&t.root.join("main/ex")).unwrap());
        assert_eq!(
            set.locate("ex/b.rs").unwrap().folder.path(),
            t.root.join("extra")
        );
    }

    #[test]
    fn nothing_is_inside_a_folder_that_was_removed_or_replaced() {
        let t = tree();
        let mut set = set(&t.root, &["extra"]);
        let file = t.root.join("extra/b.rs").to_string_lossy().into_owned();
        assert!(set.locate(&file).is_ok());
        std::fs::rename(t.root.join("extra"), t.root.join("moved")).unwrap();
        assert!(set
            .locate(&file)
            .unwrap_err()
            .contains("removed or replaced"));
        assert_eq!(set.missing().len(), 1);
        // Another folder in its place is not the one that was given.
        std::fs::create_dir(t.root.join("extra")).unwrap();
        #[cfg(unix)]
        assert!(set.locate(&file).is_err());
        // It can be given anew, and be taken out while it is gone.
        set.add(&t.root.join("extra")).unwrap();
        assert!(set.locate(&file).is_ok());
        std::fs::remove_dir(t.root.join("extra")).unwrap();
        assert!(set.remove(&t.root.join("extra")).unwrap());
        assert!(set.missing().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_replaced_by_a_link_covers_neither_end() {
        let t = tree();
        let mut set = set(&t.root, &["extra"]);
        std::fs::rename(t.root.join("extra"), t.root.join("moved")).unwrap();
        link(&t.root.join("outside"), &t.root.join("extra"));
        assert!(set.locate("../extra/secret").is_err());
        assert!(set.locate("../outside/secret").is_err());
        // Still removable by the path it was given under.
        assert!(set.remove(&t.root.join("extra")).unwrap());
    }

    /// The folder of a session as a program names it that resolved its path itself.
    #[cfg(windows)]
    #[test]
    fn a_resolved_drive_path_is_a_folder_and_a_device_is_not() {
        let tree = tree();
        let main = tree.root.join("main");
        let resolved = std::fs::canonicalize(&main).unwrap();
        assert!(resolved.to_str().unwrap().starts_with(r"\\?\"));
        assert_eq!(Folder::open(&resolved), Folder::open(&main));
        for device in [
            r"\\.\C:\",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\Null",
            r"\\?\C:",
            r"\??\C:\Windows",
        ] {
            assert!(Folder::open(Path::new(device)).is_err(), "{device}");
        }
    }

    /// A session in the home folder: ish's data folder is in it, and no tool reaches it.
    #[test]
    fn ishs_own_folders_are_never_in_the_workspace() {
        let tree = tree();
        std::fs::create_dir_all(tree.root.join("main/data/ish")).unwrap();
        let mut set = FolderSet::new(&tree.root.join("main")).unwrap();
        assert!(set.locate("data/ish/new/file").is_ok());
        set.exclude(&tree.root.join("main/data/ish"));
        set.exclude(&tree.root.join("outside"));
        for name in [
            "data/ish",
            "data/ish/new/file",
            "src/../data/ish/x",
            "data/../data/ish",
        ] {
            assert!(set.locate(name).is_err(), "{name}");
        }
        assert!(set.locate("data/ishes").is_ok());
        assert_eq!(
            set.excluded().collect::<Vec<_>>(),
            [tree.root.join("main/data/ish")]
        );
        // Not even as an extra folder.
        set.add(&tree.root.join("main/data/ish")).unwrap();
        assert!(set.locate("data/ish/x").is_err());
        #[cfg(unix)]
        {
            let link = tree.root.join("main/link");
            std::os::unix::fs::symlink(tree.root.join("main/data"), link).unwrap();
            assert!(set.locate("link/ish/x").is_err());
        }
    }

    /// `.ISH` makes the missing `.ish` where case is ignored. Linux tells the two apart.
    #[test]
    fn an_own_folder_that_is_missing_is_closed_under_other_letters() {
        let tree = tree();
        let mut set = FolderSet::new(&tree.root.join("main")).unwrap();
        set.exclude(&tree.root.join("main/.own"));
        assert!(set.locate(".own/x").is_err());
        let closed = cfg!(any(target_os = "macos", windows));
        assert_eq!(set.locate(".OWN/x").is_err(), closed);
        assert!(set.locate(".OWNER/x").is_ok());
        let sandbox = crate::LocalSandbox::new(tree.root.join("main").to_str().unwrap())
            .with_own_folders(vec![tree.root.join("main/.own")]);
        assert_eq!(sandbox.tool_write(".OWN/x", "x").is_err(), closed);
    }

    #[test]
    fn what_runs_later_is_told_from_ordinary_files() {
        let tree = tree();
        let set = FolderSet::new(&tree.root.join("main")).unwrap();
        let program = [tree.root.join("main/check.sh")];
        for name in [
            ".git/hooks/pre-commit",
            ".git/config",
            ".git",
            "sub/.GIT/config",
            ".ish/settings.json",
            ".Ish/x",
            "check.sh",
            "src/../check.sh",
            // What git reads in the folders of submodules and worktrees.
            ".git/config.worktree",
            ".git/modules/a/config",
            ".git/modules/a/config.worktree",
            ".git/modules/a/hooks/post-checkout",
            ".git/worktrees/w/config.worktree",
            // Names a file system takes for the same folder.
            ".git./config",
            ".git /config",
            ".git::$INDEX_ALLOCATION/config",
            "GIT~1/config",
            ".g\u{200c}it/config",
            ".i\u{17f}h/settings.json",
            "ISH~1/settings.json",
        ] {
            assert!(set.locate(name).unwrap().runs_later(&program), "{name}");
        }
        for name in [
            "src/a.rs",
            ".gitignore",
            ".github/x",
            "src/check.sh",
            "git",
            "git~x",
            ".gi",
        ] {
            assert!(!set.locate(name).unwrap().runs_later(&program), "{name}");
        }
        // The home folder as the workspace.
        for name in [".gitconfig", ".GitConfig", ".config/git/config"] {
            let located = set.locate(name).unwrap();
            assert!(located.runs_later(&[]), "{name}");
        }
        for name in [".config/git/ignore", "git/config", ".config/config"] {
            assert!(!set.locate(name).unwrap().runs_later(&[]), "{name}");
        }
        std::fs::create_dir_all(tree.root.join("main/dot/.config/git")).unwrap();
        let removal = |name: &str| set.removal_runs_later(set.cwd().path(), name, &[]);
        assert!(!removal("dot"));
        std::fs::write(tree.root.join("main/dot/.config/git/config"), "").unwrap();
        assert!(removal("dot") && removal("dot/.config"));
        // A session's folder that lies in one itself.
        for folder in ["main/.git/hooks", "main/.ish"] {
            std::fs::create_dir_all(tree.root.join(folder)).unwrap();
            let set = FolderSet::new(&tree.root.join(folder)).unwrap();
            assert!(set.locate("new").unwrap().runs_later(&[]), "{folder}");
        }
    }

    #[test]
    fn a_folder_too_large_to_look_through_is_not_said_to_hold_something() {
        let tree = tree();
        let many = tree.root.join("main/many");
        std::fs::create_dir_all(many.join("sub")).unwrap();
        for n in 0..5 {
            std::fs::write(many.join(format!("sub/{n}")), "").unwrap();
        }
        assert_eq!(holds_a_ruling_folder(&many, 6), Removal::Harmless);
        assert_eq!(holds_a_ruling_folder(&many, 5), Removal::Unseen);
        std::fs::create_dir(many.join(".git")).unwrap();
        assert_eq!(holds_a_ruling_folder(&many, 100), Removal::RunsLater);
        assert_eq!(
            holds_a_ruling_folder(&many.join("missing"), 9),
            Removal::Unseen
        );
    }

    /// `mv tools old`, and then a folder `Tools` in its place, where case is ignored.
    #[test]
    fn the_place_of_a_program_that_is_away_is_known_under_other_letters() {
        let tree = tree();
        let set = FolderSet::new(&tree.root.join("main")).unwrap();
        let program = [tree.root.join("main/tools/check")];
        let judged = |name: &str| {
            let removed = set.removal(set.cwd().path(), name, &program) == Removal::RunsLater;
            let written = set.locate(name).unwrap().runs_later(&program);
            (removed, written)
        };
        for (name, wanted) in [
            ("tools", (true, false)),
            ("Tools", (true, false)),
            ("TOOLS/Check", (true, true)),
            ("tool", (false, false)),
            ("Tools/other", (false, false)),
        ] {
            assert_eq!(judged(name), wanted, "{name}");
        }
        // While it is there the file system says which names are its own.
        std::fs::create_dir(tree.root.join("main/tools")).unwrap();
        std::fs::write(&program[0], "x").unwrap();
        assert_eq!(judged("tools"), (true, false));
        let same = tree.root.join("main/Tools").exists();
        assert_eq!(judged("Tools"), (same, false));
    }

    #[test]
    fn a_removal_is_judged_by_all_it_takes_along() {
        let tree = tree();
        std::fs::create_dir_all(tree.root.join("main/deep/repo/.git")).unwrap();
        std::fs::create_dir_all(tree.root.join("main/tools/bin")).unwrap();
        std::fs::write(tree.root.join("main/tools/bin/check"), "x").unwrap();
        let set = FolderSet::new(&tree.root.join("main")).unwrap();
        let program = [tree.root.join("main/tools/bin/check")];
        for name in [
            ".",
            "deep",
            "deep/repo",
            "deep/repo/.git",
            "deep/repo/.git/config",
            "tools",
            "tools/bin",
            "tools/bin/check",
            "src/../tools",
        ] {
            assert!(
                set.removal_runs_later(set.cwd().path(), name, &program),
                "{name}"
            );
        }
        for name in ["src", "src/a.rs", "missing"] {
            assert!(
                !set.removal_runs_later(set.cwd().path(), name, &program),
                "{name}"
            );
        }
        #[cfg(unix)]
        {
            // The link to the program, and a harmless one.
            link(Path::new("tools/bin/check"), &tree.root.join("main/ck"));
            link(Path::new("src/a.rs"), &tree.root.join("main/a"));
            // The link alone: another one in its place would run instead.
            let program = [tree.root.join("main/ck")];
            assert!(set.removal_runs_later(set.cwd().path(), "ck", &program));
            assert!(!set.removal_runs_later(set.cwd().path(), "a", &program));
        }
    }
}

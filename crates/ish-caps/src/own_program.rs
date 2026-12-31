//! The programs ish starts for itself (`git`, `docker`, `podman`, `ps`, the shell), found by their name.
//!
//! None is taken from a place where a session's command can write: on `PATH`, `.venv/bin/git` would be a program of
//! the model's that runs outside its sandbox. The places are those of every session of this process, since a program
//! that one session's command wrote must not be started for another one either. They are told by what gives commands
//! the place: a session's folders ([`crate::workspace::FolderSet`]), a local sandbox, and a container's mounts.

use crate::hook_command::{is_plain_name, resolve_program_where};
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Whose commands write in a place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Writers {
    /// Commands that run as the user of this process, held by nothing.
    #[default]
    Free,
    /// Those that a sandbox of the system holds to their places.
    Confined,
    /// Those of a container, which may write what this user cannot.
    Contained,
}

impl Writers {
    /// Whether they can change `path`, which lies in their `folder`.
    fn can_change(self, path: &Path, folder: &Path) -> bool {
        self == Writers::Contained || this_user_can_change(path, folder)
    }
}

/// What a command wrote stays when its session ends, so a place is kept while it is there ([`removed`]).
static WRITTEN: parking_lot::RwLock<BTreeMap<PathBuf, Writers>> =
    parking_lot::RwLock::new(BTreeMap::new());

/// As many links as Linux follows in one path.
pub const MAX_LINKS: usize = 40;

/// Where ish looks after `PATH` for the system's own programs.
#[cfg(unix)]
const SYSTEM: [&str; 2] = ["/usr/bin", "/bin"];

/// Why ish starts no program of its own by a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoProgram {
    Missing(String),
    /// The first one that was passed over.
    Changeable {
        name: String,
        at: PathBuf,
    },
}

impl std::fmt::Display for NoProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "the program '{name}' is not on PATH"),
            Self::Changeable { name, at } => write!(
                f,
                "PATH finds the program '{name}' only at '{}', where a session's commands can write; ish does not start it",
                at.display()
            ),
        }
    }
}

impl std::error::Error for NoProgram {}

impl NoProgram {
    /// What a person is told who named the program for a server.
    pub fn of_a_server(&self) -> String {
        match self {
            Self::Missing(_) => self.to_string(),
            Self::Changeable { .. } => format!(
                "{self}. Name the server's program by its absolute path: that is started as it is named"
            ),
        }
    }
}

impl From<NoProgram> for std::io::Error {
    fn from(why: NoProgram) -> Self {
        std::io::Error::new(std::io::ErrorKind::NotFound, why)
    }
}

/// A session's commands can write in `folder`: no program ish starts for itself is taken from there any more.
pub fn commands_write_in(folder: &Path) {
    written(folder, Writers::Free);
}

/// `folder`, a resolved path ish made for a session's commands, was removed with all in it: nothing a command
/// wrote there is left to start, so its entries go, which else grow with every session of the process.
pub(crate) fn removed(folder: &Path) {
    if std::fs::symlink_metadata(folder).is_err() {
        WRITTEN
            .write()
            .retain(|known, _| !known.starts_with(folder));
    }
}

/// [`commands_write_in`] of commands that a sandbox of the system holds to such folders.
pub fn confined_commands_write_in(folder: &Path) {
    written(folder, Writers::Confined);
}

/// [`commands_write_in`] of the commands of a container, which has `folder` as a mount.
pub(crate) fn containers_write_in(folder: &Path) {
    written(folder, Writers::Contained);
}

fn written(folder: &Path, by: Writers) {
    let folder = canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let known = WRITTEN.read().get(&folder).copied();
    if known.is_none_or(|known| by > known) {
        let mut written = WRITTEN.write();
        let known = written.entry(folder).or_default();
        *known = by.max(*known);
    }
}

/// Whether a session's command can change what `path` (absolute) stands for: the file it leads to, or a link on the
/// way there.
pub fn commands_can_change(path: &Path) -> bool {
    can_change(path, Writers::Free)
}

/// [`commands_can_change`] of the commands of `from` and those listed after it.
fn can_change(path: &Path, from: Writers) -> bool {
    let written = WRITTEN.read();
    // Each path by its true place: a link by where it lies, not by what it leads to.
    let changeable = |path: &Path| {
        written.iter().any(|(folder, by)| {
            *by >= from
                && strip_canonical_prefix(path, folder).is_some()
                && by.can_change(path, folder)
        })
    };
    if canonicalize(path).map_or_else(|_| changeable(path), |real| changeable(&real)) {
        return true;
    }
    links_on_the_way(path).iter().any(|link| {
        let place = link.parent().zip(link.file_name());
        place.is_some_and(|(parent, name)| {
            let parent = canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            changeable(&parent.join(name))
        })
    })
}

/// Whether this process's user can put something else at `path`, which lies in `folder`: write to it, or replace it or
/// a folder on the way. What the user owns counts whatever its mode says, since the owner can change that. A session that works in `/` does not make the system's programs its own.
#[cfg(unix)]
fn this_user_can_change(path: &Path, folder: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: the call cannot fail.
    let user = unsafe { libc::geteuid() };
    let writable = |path: &Path| {
        if std::fs::metadata(path).is_ok_and(|kept| kept.uid() == user) {
            return true;
        }
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return true;
        };
        // SAFETY: `path` ends with a NUL and is only read.
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    };
    // A link's own permissions say nothing; the folder it lies in decides.
    let itself = !path.is_symlink() && writable(path);
    itself
        || path
            .ancestors()
            .skip(1)
            .take_while(|above| above.starts_with(folder))
            .any(writable)
}

/// Windows tells it only by trying.
#[cfg(not(unix))]
fn this_user_can_change(_path: &Path, _folder: &Path) -> bool {
    true
}

/// The program an application names `name` for a server of its own, on `path`: where a sandbox holds commands to their
/// places, none from such a place. `None`: nothing holds any, and the system looks for it as always.
pub(crate) fn server_program_on(name: &str, path: &OsStr) -> Option<Result<PathBuf, NoProgram>> {
    let holds = WRITTEN.read().values().any(|by| *by > Writers::Free);
    (holds && is_plain_name(name)).then(|| look(name, path, std::iter::empty(), Writers::Confined))
}

/// The program `name` that ish starts for itself, as an absolute path: the first on this process's `PATH` that no
/// session's command can change.
pub fn own_program(name: &str) -> Result<PathBuf, NoProgram> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    own_program_on(name, &path, std::iter::empty())
}

/// [`own_program`] on `path`, a value of `PATH`, and then in the folders `more`.
pub fn own_program_on(
    name: &str,
    path: &OsStr,
    more: impl IntoIterator<Item = PathBuf>,
) -> Result<PathBuf, NoProgram> {
    look(name, path, more, Writers::Free)
}

fn look(
    name: &str,
    path: &OsStr,
    more: impl IntoIterator<Item = PathBuf>,
    from: Writers,
) -> Result<PathBuf, NoProgram> {
    let mut passed_over = None;
    let found = is_plain_name(name)
        .then(|| {
            let entries = std::env::split_paths(path).chain(more);
            resolve_program_where(name, entries, &mut |file| {
                let changeable = can_change(file, from);
                if changeable {
                    passed_over.get_or_insert_with(|| file.to_path_buf());
                }
                !changeable
            })
        })
        .flatten();
    found.ok_or_else(|| match passed_over {
        Some(at) => NoProgram::Changeable {
            name: name.to_string(),
            at,
        },
        None => NoProgram::Missing(name.to_string()),
    })
}

/// A program of the system, also where `PATH` does not name its folder.
#[cfg(unix)]
pub fn system_program(name: &str) -> Result<PathBuf, NoProgram> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    own_program_on(name, &path, SYSTEM.map(PathBuf::from))
}

/// The links that are followed to open `path` (absolute), each by its own place.
pub fn links_on_the_way(path: &Path) -> Vec<PathBuf> {
    let mut links: Vec<PathBuf> = Vec::new();
    let mut at = PathBuf::new();
    let parts = |path: &Path| -> Vec<std::ffi::OsString> {
        let parts = path
            .components()
            .map(|part| part.as_os_str().to_os_string());
        parts.rev().collect()
    };
    let mut left = parts(path);
    while let Some(part) = left.pop() {
        if Path::new(&part) == Path::new("..") {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        match std::fs::read_link(&next) {
            Ok(target) if links.len() < MAX_LINKS => {
                links.push(next);
                if target.is_absolute() {
                    at = PathBuf::new();
                }
                left.extend(parts(&target));
            }
            _ => at = next,
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in program that a lookup can find.
    fn program(folder: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let file = folder.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        });
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        file
    }

    fn found(name: &str, entries: &[PathBuf]) -> Result<PathBuf, NoProgram> {
        let path = std::env::join_paths(entries).unwrap();
        own_program_on(name, &path, std::iter::empty())
    }

    #[test]
    fn a_program_in_a_folder_commands_write_in_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        let (work, system) = (root.join("work"), root.join("system"));
        let theirs = program(&work.join(".venv/bin"), "tool");
        let own = program(&system, "tool");
        let entries = [work.join(".venv/bin"), system];
        // Before a session has the folder it is one like any other.
        assert_eq!(found("tool", &entries), Ok(theirs.clone()));
        commands_write_in(&work);
        assert_eq!(found("tool", &entries), Ok(own));
        // Nothing else is left: said, with the place, and no name to look up again.
        let error = found("tool", &entries[..1]).unwrap_err();
        assert_eq!(
            error,
            NoProgram::Changeable {
                name: "tool".into(),
                at: theirs
            }
        );
        assert!(error.to_string().contains("does not start it"), "{error}");
        assert_eq!(
            found("no-such-tool", &entries),
            Err(NoProgram::Missing("no-such-tool".into()))
        );
    }

    #[test]
    fn a_path_entry_that_is_not_absolute_finds_nothing() {
        // `Cargo.toml`'s folder is where the tests run: the file is there, by a relative entry only.
        let here = std::env::current_dir().unwrap();
        let folder = tempfile::tempdir_in(&here).unwrap();
        program(folder.path(), "tool");
        let relative = PathBuf::from(folder.path().file_name().unwrap());
        assert!(relative
            .join(if cfg!(windows) { "tool.exe" } else { "tool" })
            .is_file());
        for entry in [
            relative.clone(),
            Path::new(".").join(&relative),
            PathBuf::new(),
            ".".into(),
        ] {
            let answer = found("tool", std::slice::from_ref(&entry));
            assert_eq!(answer, Err(NoProgram::Missing("tool".into())), "{entry:?}");
        }
        for name in ["", ".", "..", "a/tool", "./tool"] {
            assert!(
                found(name, &[folder.path().to_path_buf()]).is_err(),
                "{name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_counts_where_it_lies_and_where_it_leads() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        let (work, system) = (root.join("work"), root.join("system"));
        let theirs = program(&work.join("bin"), "tool");
        let own = program(&system, "tool");
        // From outside into the folder, by the file and by the folder of `PATH`; and from the folder to outside, where
        // a command can lead the link elsewhere.
        std::fs::create_dir(root.join("file")).unwrap();
        std::os::unix::fs::symlink(&theirs, root.join("file/tool")).unwrap();
        std::os::unix::fs::symlink(work.join("bin"), root.join("folder")).unwrap();
        std::os::unix::fs::symlink(&system, work.join("out")).unwrap();
        std::os::unix::fs::symlink(work.join("out"), root.join("through")).unwrap();
        commands_write_in(&work);
        for entry in ["file", "folder", "work/out", "through"] {
            let entries = [root.join(entry), system.clone()];
            assert_eq!(found("tool", &entries), Ok(own.clone()), "{entry}");
            assert!(found("tool", &entries[..1]).is_err(), "{entry}");
        }
        // A link between places no command writes in is fine.
        std::os::unix::fs::symlink(&system, root.join("alias")).unwrap();
        assert_eq!(
            found("tool", &[root.join("alias")]),
            Ok(root.join("alias/tool"))
        );
    }

    /// A session at the top of a file system, as an application in a container has it: what its user can neither write
    /// nor own is still the system's. (Asked directly: the place is kept for every test of this process.)
    #[cfg(unix)]
    #[test]
    fn the_systems_programs_are_not_the_commands() {
        // SAFETY: the call cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            println!("not run here: root writes everywhere");
            return;
        }
        let env = canonicalize(Path::new("/usr/bin/env")).unwrap();
        for by in [Writers::Free, Writers::Confined] {
            assert!(!by.can_change(&env, Path::new("/")), "{by:?}");
        }
        // A container may run as another user.
        assert!(Writers::Contained.can_change(&env, Path::new("/")));
    }

    /// The owner of a folder or a program can give itself the right to write.
    #[cfg(unix)]
    #[test]
    fn what_the_user_owns_counts_whatever_its_mode_says() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        let (work, brew) = (root.join("work"), root.join("homebrew/bin"));
        let theirs = program(&work.join("bin"), "tool");
        let own = program(&brew, "tool");
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        for path in [&theirs, &work.join("bin"), &work] {
            mode(path, 0o555);
        }
        commands_write_in(&work);
        let entries = [work.join("bin"), brew];
        // A folder of the user's where no command writes, as that of Homebrew, is one like any other.
        assert_eq!(found("tool", &entries), Ok(own));
        let refused = found("tool", &entries[..1]);
        for path in [&work, &work.join("bin")] {
            mode(path, 0o755);
        }
        assert!(matches!(refused, Err(NoProgram::Changeable { .. })));
    }

    #[test]
    fn a_folder_beside_with_a_longer_name_is_another_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("work")).unwrap();
        let own = program(&root.join("work-tools"), "tool");
        commands_write_in(&root.join("work"));
        assert_eq!(found("tool", &[root.join("work-tools")]), Ok(own));
    }

    /// The folders ish makes for a session's commands go with the session, and so do their entries here; a
    /// workspace stays, since what a command wrote there stays too.
    #[cfg(unix)]
    #[test]
    fn a_removed_temporary_folder_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let top = canonicalize(dir.path()).unwrap();
        let (output, workspace) = (top.join("output"), top.join("workspace"));
        let inner = output.join("tmp").join("made-by-a-command");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        for folder in [&output.join("tmp"), &inner, &workspace] {
            confined_commands_write_in(folder);
        }
        crate::confine::remove_call_folders(&output).unwrap();
        let known = |folder: &Path| WRITTEN.read().contains_key(folder);
        assert!(!known(&output.join("tmp")) && !known(&inner));
        assert!(known(&workspace));
    }
}

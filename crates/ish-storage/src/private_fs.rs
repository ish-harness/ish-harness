//! Owner-only files and folders for stores that hold conversation data (prompts, tool output, history).
//!
//! Unix: a database file is created with mode 0600 *before* SQLite opens it, so there is no moment when
//! another user can read it; SQLite gives the `-wal` and `-shm` files the mode of the database file.
//! A database that already exists is tightened (group and other bits removed, never widened), and so are
//! `-wal`/`-shm` files left by an earlier version. A folder is made 0700 only when ish creates it: the mode
//! of a folder that already exists is never changed, since a store may be pointed at a project folder or
//! at the home folder.
//!
//! Windows: new files and folders inherit the ACL of the user profile folder they are created in, which
//! grants access to the owner, administrators and SYSTEM only. Nothing is done there.

use std::io;
use std::path::Path;

/// Create `dir` and its missing parents. Only the last component, when it is missing, gets mode 0700
/// (Unix); missing parents get the default mode and existing folders keep theirs.
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => Ok(()),
            // Created by another thread or process meanwhile: it keeps whatever mode it was given.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Make the database file at `path` readable by the owner only. Call before opening the database.
///
/// * A file that does not exist is created empty with mode 0600 (Unix) and nothing else is done to it;
///   that is a hard guarantee, and on a filesystem without modes the creation still succeeds.
/// * A file that exists, and its `-wal`/`-shm`, are tightened on a best-effort basis (group and other
///   bits removed). A store that opened before must keep opening on a FAT/exFAT volume, a read-only or
///   network filesystem, or a file owned by another user, where the mode cannot be changed: that is not
///   an error. The returned warning says what could not be tightened (`None` when nothing went wrong);
///   the caller may surface it.
///
/// Paths that are not plain files (`:memory:`, `file:` URIs, empty) are left alone.
pub fn prepare_private_database(path: &Path) -> io::Result<Option<String>> {
    #[cfg(unix)]
    {
        prepare_with(path, &chmod)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(None)
    }
}

#[cfg(unix)]
fn prepare_with(
    path: &Path,
    chmod: &dyn Fn(&Path, u32) -> io::Result<()>,
) -> io::Result<Option<String>> {
    let text = path.to_string_lossy();
    if text.is_empty() || text == ":memory:" || text.starts_with("file:") {
        return Ok(None);
    }
    {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let mut warnings = Vec::new();
        for file in [
            path.to_path_buf(),
            sibling(path, "-wal"),
            sibling(path, "-shm"),
        ] {
            if let Some(warning) = tighten(&file, chmod) {
                warnings.push(warning);
            }
        }
        Ok((!warnings.is_empty()).then(|| warnings.join("; ")))
    }
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(unix)]
fn sibling(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Remove group and other permissions from an existing file; a missing file is fine. Failing to do so
/// is a warning, not an error.
#[cfg(unix)]
fn tighten(path: &Path, chmod: &dyn Fn(&Path, u32) -> io::Result<()>) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "could not check the mode of {}: {error}",
                path.display()
            ))
        }
    };
    let mode = meta.permissions().mode();
    if mode & 0o077 == 0 {
        return None;
    }
    chmod(path, mode & 0o700).err().map(|error| {
        format!(
            "could not restrict {} to its owner (mode {:o} kept): {error}",
            path.display(),
            mode & 0o777
        )
    })
}

#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard};
    static UMASK: Mutex<()> = Mutex::new(());

    /// Sets the process umask to 022 (the common default) and restores it when dropped, also on panic.
    /// The process umask is global, so every test that sets it holds the lock: they run one at a time.
    /// No other test in this binary depends on the umask.
    pub struct Umask022 {
        old: libc::mode_t,
        _lock: MutexGuard<'static, ()>,
    }

    impl Umask022 {
        pub fn set() -> Umask022 {
            let lock = UMASK.lock().unwrap_or_else(|e| e.into_inner());
            let old = unsafe { libc::umask(0o022) };
            Umask022 { old, _lock: lock }
        }
    }

    impl Drop for Umask022 {
        fn drop(&mut self) {
            unsafe { libc::umask(self.old) };
        }
    }

    pub fn with_umask_022<T>(body: impl FnOnce() -> T) -> T {
        let _umask = Umask022::set();
        body()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::test_support::with_umask_022;
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn new_folder_is_0700_and_existing_folder_is_left_alone() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let existing = root.path().join("project");
            std::fs::create_dir(&existing).unwrap();
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
            create_private_dir_all(&existing).unwrap();
            assert_eq!(mode(&existing), 0o755);

            let fresh = root.path().join("a/b/ish");
            create_private_dir_all(&fresh).unwrap();
            assert_eq!(mode(&fresh), 0o700);
            // missing parents are not private folders of ish's own: default mode
            assert_eq!(mode(&root.path().join("a/b")), 0o755);
        });
    }

    #[test]
    fn database_is_0600_and_existing_one_is_tightened_with_wal_and_shm() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            assert_eq!(prepare_private_database(&db).unwrap(), None);
            assert_eq!(mode(&db), 0o600);
            for suffix in ["", "-wal", "-shm"] {
                let file = sibling(&db, suffix);
                std::fs::write(&file, b"x").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            assert_eq!(prepare_private_database(&db).unwrap(), None);
            for suffix in ["", "-wal", "-shm"] {
                assert_eq!(mode(&sibling(&db, suffix)), 0o600, "{suffix}");
            }
            assert_eq!(std::fs::read(&db).unwrap(), b"x", "content is kept");
        });
    }

    #[test]
    fn prepare_opens_when_chmod_is_refused_and_still_creates_new_files_0600() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let refused = |_: &Path, _: u32| Err(io::Error::from_raw_os_error(libc::EPERM));
            let existing = root.path().join("old.db");
            std::fs::write(&existing, b"x").unwrap();
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o664)).unwrap();
            let warning = prepare_with(&existing, &refused).unwrap();
            assert!(warning.is_some_and(|w| w.contains("could not restrict")));
            let fresh = root.path().join("new.db");
            assert_eq!(prepare_with(&fresh, &refused).unwrap(), None);
            assert_eq!(mode(&fresh), 0o600, "created owner-only, no chmod needed");
        });
    }

    #[test]
    fn a_mode_that_cannot_be_changed_is_a_warning_not_an_error() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            std::fs::write(&db, b"x").unwrap();
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o664)).unwrap();
            // What a FAT volume or a file of another user answers to chmod.
            let refused = |_: &Path, _: u32| Err(io::Error::from_raw_os_error(libc::EPERM));
            let warning = tighten(&db, &refused).expect("a warning");
            assert!(warning.contains("could not restrict"), "{warning}");
            assert!(warning.contains("664"), "{warning}");
            assert_eq!(mode(&db), 0o664, "unchanged");
            // A file with nothing to tighten, or a missing one, says nothing.
            assert_eq!(tighten(&root.path().join("none"), &refused), None);
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(tighten(&db, &refused), None);
        });
    }
}

//! Owner-only output: the folders and files ish creates for stored tool output, shell output and
//! background logs.
//!
//! Unix: a folder ish creates gets mode 0700 and a file 0600, set when it is created (never changed
//! afterwards), whatever the umask. A folder that already exists (a caller's `with_output_dir`) keeps
//! its mode; the files inside still get 0600.
//!
//! Windows: new files and folders inherit the ACL of the folder they are created in; nothing is done.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Create `dir` and its missing parents; only a missing last component is made owner-only.
pub(crate) fn create_dir_all(dir: &Path) -> io::Result<()> {
    ish_storage::private_fs::create_private_dir_all(dir)
}

fn options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Create (or truncate) a file for writing, owner-only.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    options().write(true).create(true).truncate(true).open(path)
}

/// Open a file for appending, creating it owner-only.
#[cfg_attr(not(unix), allow(dead_code))] // only the Unix log writers append
pub(crate) fn append_file(path: &Path) -> io::Result<File> {
    options().create(true).append(true).open(path)
}

/// Write `bytes` to a new or truncated owner-only file.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    io::Write::write_all(&mut create_file(path)?, bytes)
}

/// The user this process acts as: the effective uid, which owns what it creates (`ish-<uid>` folders are
/// named after it and checked against it).
#[cfg(unix)]
pub(crate) fn own_uid() -> u32 {
    // SAFETY: neither call has preconditions or can fail.
    let ids = unsafe {
        Uids {
            real: libc::getuid(),
            effective: libc::geteuid(),
        }
    };
    ids.owner()
}

#[cfg(unix)]
struct Uids {
    #[cfg_attr(not(test), allow(dead_code))]
    real: u32,
    effective: u32,
}

#[cfg(unix)]
impl Uids {
    /// The owner of what the process creates.
    fn owner(&self) -> u32 {
        self.effective
    }
}

/// Make `dir` (a per-user folder under a shared temp folder) usable: create it owner-only when
/// missing, and refuse it when it is not a real folder owned by `uid` (a link, or a folder another
/// user made first) or when other users could write in it (they may have planted entries there). A
/// folder `uid` owns that others could only read or enter is tightened to 0700.
/// Windows and other non-Unix systems: the temp folder is already per-user; nothing is done.
#[cfg_attr(not(unix), allow(dead_code))] // per-user folders are a Unix concern
pub(crate) fn ensure_user_dir(dir: &Path, uid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not a folder", dir.display()),
            ));
        }
        if meta.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} belongs to another user", dir.display()),
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} could be written by other users; it is left alone",
                    dir.display()
                ),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_missing_user_folder_is_made_0700_and_an_open_one_of_ours_is_tightened() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let fresh = temp.path().join("ish-fresh");
        ensure_user_dir(&fresh, uid).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let open = temp.path().join("ish-open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_user_dir(&open, uid).unwrap();
        assert_eq!(mode(&open), 0o700);
    }

    /// Others could have planted entries in a folder of ours they could write in: it is refused, not tightened.
    #[test]
    fn a_folder_of_ours_others_could_write_in_is_refused_and_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        for open in [0o777, 0o770, 0o722, 0o702] {
            let dir = temp.path().join(format!("ish-{open:o}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(open)).unwrap();
            let error = ensure_user_dir(&dir, uid).unwrap_err();
            assert!(
                error.to_string().contains("written by other users"),
                "{error}"
            );
            assert_eq!(mode(&dir), open, "the folder is left as it was");
        }
    }

    #[test]
    fn a_folder_another_user_made_first_is_refused_and_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let theirs = temp.path().join("ish-theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The folder is ours; asking as a different user makes it "someone else's".
        let error = ensure_user_dir(&theirs, uid + 1).unwrap_err();
        assert!(error.to_string().contains("another user"), "{error}");
        assert_eq!(
            mode(&theirs),
            0o755,
            "a folder that is not ours is not touched"
        );
    }

    #[test]
    fn the_owner_is_the_effective_uid() {
        let ids = Uids {
            real: 65534,
            effective: 4242,
        };
        assert_ne!(ids.owner(), ids.real);
        assert_eq!(ids.owner(), 4242);
        // What this process creates belongs to `own_uid`.
        let made = tempfile::tempdir().unwrap();
        assert_eq!(std::fs::metadata(made.path()).unwrap().uid(), own_uid());
    }

    /// The per-user folder is named after, created by and checked against the effective uid. Making the real
    /// and effective uids differ needs root, so the whole path is checked only when the tests run as root;
    /// `the_owner_is_the_effective_uid` checks the choice for everyone.
    #[test]
    fn the_per_user_folder_is_the_effective_users() {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("not run: needs root");
            return;
        }
        const REAL: libc::uid_t = 65534;
        const EFFECTIVE: libc::uid_t = 4242;
        let temp = tempfile::tempdir().unwrap();
        // A shared temp folder, as /tmp is.
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        let temp_path = temp.path().to_path_buf();
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork");
        if pid == 0 {
            let code = (|| {
                if unsafe { libc::setgid(EFFECTIVE) } != 0
                    || unsafe { libc::setreuid(REAL, EFFECTIVE) } != 0
                {
                    return 2;
                }
                let root = crate::os_sandbox::per_user_root_in(&temp_path, own_uid());
                if root.file_name() != Some(std::ffi::OsStr::new("ish-4242")) {
                    return 3;
                }
                if ensure_user_dir(&root, own_uid()).is_err() {
                    return 4;
                }
                match std::fs::symlink_metadata(&root) {
                    Ok(meta) if meta.uid() == EFFECTIVE && mode(&root) == 0o700 => 0,
                    _ => 5,
                }
            })();
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        assert!(libc::WIFEXITED(status), "{status}");
        assert_eq!(libc::WEXITSTATUS(status), 0, "the child's check failed");
    }

    #[test]
    fn a_link_in_place_of_the_folder_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(temp.path()).unwrap().uid();
        let target = temp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = temp.path().join("ish-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = ensure_user_dir(&link, uid).unwrap_err();
        assert!(error.to_string().contains("not a folder"), "{error}");
    }
}

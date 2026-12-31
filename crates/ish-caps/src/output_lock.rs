//! Which output folders are in use, and the removal of the ones nobody uses.
//!
//! A sandbox's own output folder holds a lock file, [`LOCK_FILE`], that every process using the folder keeps
//! open: the ish process that made the folder, and the job supervisor of each call that writes into it (which
//! may outlive that process with a background job). A folder is in use while any of them holds it, and the
//! system lets go of the lock however a process ends, so a crash never leaves a folder looking used.
//!
//! * Unix: users hold a shared `flock`; the sweep takes an exclusive one, which it gets only when nobody holds it.
//! * Windows: users open the file allowing others to read and write it but not to delete it; the sweep opens it
//!   allowing nothing, which works only when nobody has it open.
//!
//! The sweep ([`sweep_once`]) looks only at the folders a sandbox names for itself (32 hex digits). The folder of
//! a session is kept until the session is deleted, however long no process uses it.
//! (Stored MCP results have a folder of their own, a session's kept as long: `mcp::model_output`.)

use crate::private::Held;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// The lock file inside an output folder. The job supervisor (`supervisor/main.rs`) knows the same name.
pub(crate) const LOCK_FILE: &str = ".ish-in-use";

/// A folder without a lock file (made by an earlier version, or by a process that died while making it) is
/// removed only when nothing in it changed for this long.
const UNLOCKED_FOLDER_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The most sandbox folders one sweep looks at, and the longest it takes.
const SWEEP_MAX_FOLDERS: usize = 1024;
const SWEEP_MAX_TIME: Duration = Duration::from_secs(2);

/// Keeps one output folder in use until it is dropped.
#[derive(Debug)]
pub(crate) struct FolderLock {
    #[cfg_attr(not(unix), allow(dead_code))] // Windows: the open handle is the lock
    file: Held,
    path: PathBuf,
}

impl FolderLock {
    /// Marks `folder`, which exists, as used by this process.
    pub(crate) fn hold(folder: &Path) -> io::Result<FolderLock> {
        let path = folder.join(LOCK_FILE);
        let file = platform::hold(folder, &path)?;
        Ok(FolderLock { file, path })
    }

    /// Whether the lock file is still the one this process holds (a cleaner of the temp folder may have removed it).
    pub(crate) fn in_place(&self) -> bool {
        #[cfg(unix)]
        {
            platform::same_file(&self.file, &self.path)
        }
        #[cfg(not(unix))]
        {
            // The file cannot be removed while this process has it open.
            self.path.exists()
        }
    }
}

/// The lock of `folder` when no process holds it, to be kept while the folder's owner is settled; `None` while one does.
/// A folder without a lock file is held by nobody.
pub(crate) fn unheld(folder: &Path) -> Option<Option<Held>> {
    match platform::take_unheld(&folder.join(LOCK_FILE)) {
        Ok(file) => Some(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
        // SAFETY: the descriptor is open for as long as `file` lives.
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn open(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }

    pub(super) fn same_file(file: &File, path: &Path) -> bool {
        match (file.metadata(), fs::symlink_metadata(path)) {
            (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
            _ => false,
        }
    }

    pub(super) fn hold(folder: &Path, path: &Path) -> io::Result<Held> {
        match open(path) {
            Ok(file) => {
                flock(&file, libc::LOCK_SH)?;
                if same_file(&file, path) {
                    return Ok(Held(file));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Locked under another name first: a lock file is never seen before somebody holds it.
        let unnamed = folder.join(format!("{LOCK_FILE}.{}", uuid::Uuid::new_v4().simple()));
        let file = Held(crate::private::create_file(&unnamed)?);
        let named = flock(&file, libc::LOCK_SH).and_then(|()| fs::rename(&unnamed, path));
        if let Err(error) = named {
            let _ = fs::remove_file(&unnamed);
            return Err(error);
        }
        Ok(file)
    }

    /// The lock, when nobody holds it: nobody can take it while the answer is kept.
    pub(super) fn take_unheld(path: &Path) -> io::Result<Held> {
        let file = Held(open(path)?);
        flock(&file, libc::LOCK_EX)?;
        Ok(file)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    /// FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
    const SHARED: u32 = 0x1 | 0x2;
    /// FILE_FLAG_OPEN_REPARSE_POINT: a link is opened itself, never followed.
    const NO_FOLLOW: u32 = 0x0020_0000;

    pub(super) fn hold(_folder: &Path, path: &Path) -> io::Result<Held> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(SHARED)
            .custom_flags(NO_FOLLOW)
            .open(path)
            .map(Held)
    }

    pub(super) fn take_unheld(path: &Path) -> io::Result<Held> {
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(NO_FOLLOW)
            .open(path)
            .map(Held)
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;

    fn unsupported() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }
    pub(super) fn hold(_folder: &Path, _path: &Path) -> io::Result<Held> {
        Err(unsupported())
    }
    pub(super) fn take_unheld(_path: &Path) -> io::Result<Held> {
        Err(unsupported())
    }
}

/// Holds `folder` when no process uses it, so that none does until the answer is dropped (it is `None` inside
/// when the folder has no lock file). `None`: it is in use.
pub(crate) fn take_unused(folder: &Path) -> Option<Option<Held>> {
    match platform::take_unheld(&folder.join(LOCK_FILE)) {
        Ok(lock) => Some(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// Removes the output folders nobody uses, the first time this process calls it. It reports nothing: a folder
/// that cannot be removed now is left for a later process.
pub(crate) fn sweep_once(base: impl FnOnce() -> io::Result<Option<PathBuf>>) {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        if let Ok(Some(base)) = base() {
            sweep(&base, SystemTime::now());
        }
    });
}

/// One sweep of `base`, the folder that holds the output folders of this user.
fn sweep(base: &Path, now: SystemTime) {
    let started = Instant::now();
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut looked_at = 0;
    for entry in entries.flatten() {
        if looked_at == SWEEP_MAX_FOLDERS || started.elapsed() >= SWEEP_MAX_TIME {
            return;
        }
        // The entry's own type: a link to a folder is not a folder here.
        if !names_a_sandbox(&entry.file_name()) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        looked_at += 1;
        let _ = remove_if_unused(&entry.path(), now, started);
    }
}

/// Whether `name` is one a sandbox gives its own output folder: a UUID as 32 lowercase hex digits.
fn names_a_sandbox(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.len() == 32
            && name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn remove_if_unused(folder: &Path, now: SystemTime, started: Instant) -> io::Result<()> {
    let lock_path = folder.join(LOCK_FILE);
    let lock = match platform::take_unheld(&lock_path) {
        Ok(lock) => Some(lock),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !unchanged_for(folder, now, UNLOCKED_FOLDER_AGE)? {
                return Ok(());
            }
            None
        }
        Err(error) => return Err(error),
    };
    for entry in fs::read_dir(folder)? {
        // Out of time: the lock file is still there, so a later sweep goes on from here.
        if started.elapsed() >= SWEEP_MAX_TIME {
            return Ok(());
        }
        let entry = entry?;
        if lock.is_some() && entry.file_name() == LOCK_FILE {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?; // links inside are removed, not followed
        } else {
            // Windows: a link to a folder is removed as a folder.
            fs::remove_file(entry.path()).or_else(|_| fs::remove_dir(entry.path()))?;
        }
    }
    #[cfg(unix)]
    if lock.is_some() {
        fs::remove_file(&lock_path)?;
    }
    // Windows removes no file that is open without delete sharing: let go of it first.
    let held = lock.is_some();
    drop(lock);
    if cfg!(not(unix)) && held {
        fs::remove_file(&lock_path)?;
    }
    fs::remove_dir(folder)?;
    crate::output_mask::forget_removed();
    Ok(())
}

/// Whether neither `folder` nor an entry directly in it changed in the last `age`. A time in the future counts
/// as a change.
fn unchanged_for(folder: &Path, now: SystemTime, age: Duration) -> io::Result<bool> {
    let old = |meta: fs::Metadata| -> io::Result<bool> {
        Ok(now
            .duration_since(meta.modified()?)
            .is_ok_and(|since| since > age))
    };
    if !old(fs::symlink_metadata(folder)?)? {
        return Ok(false);
    }
    for entry in fs::read_dir(folder)? {
        if !old(entry?.metadata()?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};

    const HOLD: &str = "ISH_TEST_HOLD_OUTPUT_FOLDER";

    fn folder(base: &Path) -> PathBuf {
        let folder = base.join(uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("bash-1.out"), "output").unwrap();
        fs::create_dir(folder.join("jobs")).unwrap();
        fs::write(folder.join("jobs").join("1.log"), "log").unwrap();
        folder
    }

    /// The time a folder made now is seen at once it is more than a day old.
    fn after_a_day() -> SystemTime {
        SystemTime::now() + UNLOCKED_FOLDER_AGE + Duration::from_secs(60)
    }

    /// Not a test of its own: the process that holds a folder for `a_folder_another_process_holds_stays`.
    /// A process that starts meanwhile holds a copy of the lock's descriptor until it runs its program.
    #[cfg(unix)]
    #[test]
    fn a_folder_done_with_is_free_although_a_copy_of_its_lock_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let lock = FolderLock::hold(dir.path()).unwrap();
        let copy = lock.file.try_clone().unwrap();
        assert!(unheld(dir.path()).is_none());
        drop(lock);
        assert!(unheld(dir.path()).is_some());
        drop(copy);
    }

    #[test]
    fn hold_a_folder_until_stdin_closes() {
        let Some(folder) = std::env::var_os(HOLD) else {
            return;
        };
        let _lock = FolderLock::hold(Path::new(&folder)).unwrap();
        println!("held");
        std::io::stdout().flush().unwrap();
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    /// Ends its process when the test ends, also by a panic.
    struct Holder(Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_folder_another_process_holds_stays_and_goes_once_that_process_died() {
        let base = tempfile::tempdir().unwrap();
        let folder = folder(base.path());
        let mut holder = Holder(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("output_lock::tests::hold_a_folder_until_stdin_closes")
                .env(HOLD, &folder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let output = BufReader::new(holder.0.stdout.take().unwrap());
        assert!(
            output.lines().any(|line| line.unwrap().contains("held")),
            "the other process did not hold the folder"
        );
        // However old it is.
        sweep(base.path(), after_a_day());
        assert_eq!(
            fs::read_to_string(folder.join("bash-1.out")).unwrap(),
            "output"
        );
        assert!(folder.join("jobs").join("1.log").exists());

        // It dies without cleaning up.
        holder.0.kill().unwrap();
        holder.0.wait().unwrap();
        sweep(base.path(), SystemTime::now());
        assert!(!folder.exists(), "nobody holds it any more");
    }

    #[test]
    fn a_folder_without_a_lock_file_goes_only_when_it_is_old() {
        let base = tempfile::tempdir().unwrap();
        let folder = folder(base.path());
        sweep(base.path(), SystemTime::now());
        assert!(folder.join("bash-1.out").exists(), "it is fresh");
        sweep(base.path(), after_a_day());
        assert!(!folder.exists(), "it is old");
    }

    /// The folder of a session holds outputs its next turn reads, after a restart too; other names are not ish's.
    #[test]
    fn only_folders_a_sandbox_named_are_swept() {
        let base = tempfile::tempdir().unwrap();
        let names = ["session-abc", "notes", "0123456789ABCDEF0123456789ABCDEF"];
        for name in names {
            fs::create_dir(base.path().join(name)).unwrap();
            fs::write(base.path().join(name).join("kept"), "kept").unwrap();
        }
        let file = base.path().join("0123456789abcdef0123456789abcde0");
        fs::write(&file, "a file").unwrap();
        sweep(base.path(), after_a_day());
        for name in names {
            assert!(base.path().join(name).join("kept").exists(), "{name}");
        }
        assert!(file.exists());
    }

    #[test]
    fn a_link_is_not_followed() {
        let base = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let target = folder(elsewhere.path());
        let link = base.path().join(uuid::Uuid::new_v4().simple().to_string());
        // An unused folder holding a link: the link goes, what it names stays.
        let unused = folder(base.path());
        // Never held here: a process another test starts would keep a held lock for a moment.
        fs::write(unused.join(LOCK_FILE), "").unwrap();
        link_folder(&target, &link);
        link_folder(&target, &unused.join("link"));
        sweep(base.path(), after_a_day());
        assert!(fs::symlink_metadata(&link).is_ok(), "the link itself stays");
        assert!(!unused.exists());
        assert_eq!(
            fs::read_to_string(target.join("bash-1.out")).unwrap(),
            "output"
        );
        assert!(target.join("jobs").join("1.log").exists());
    }

    #[cfg(unix)]
    fn link_folder(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    /// A junction, which needs no privilege.
    #[cfg(windows)]
    fn link_folder(target: &Path, link: &Path) {
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
    }

    #[test]
    fn a_lock_whose_file_was_removed_is_not_in_place() {
        let base = tempfile::tempdir().unwrap();
        let lock = FolderLock::hold(base.path()).unwrap();
        assert!(lock.in_place());
        if cfg!(unix) {
            fs::remove_file(base.path().join(LOCK_FILE)).unwrap();
            assert!(!lock.in_place());
            assert!(FolderLock::hold(base.path()).unwrap().in_place());
        } else {
            assert!(fs::remove_file(base.path().join(LOCK_FILE)).is_err());
        }
    }
}

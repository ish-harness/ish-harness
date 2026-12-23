//! The removal of a session's output folder for good.
//!
//! Others may be at work in the folder at that moment: a masking writes its marks, a call that was given up
//! stores its result, the writer of a log begins it. Two rules make the removal hold:
//!
//! * nothing in this process makes the folder, or one in it, again ([`create`]);
//! * the folder is moved aside before it is emptied ([`remove`]), so that whoever makes a file by its name
//!   finds no folder. A file made in it all the same is removed too: it is emptied again. What cannot be
//!   removed for longer than [`REMOVAL_WAITS`] is an error for the caller, who tells the user. A removal
//!   that was cut short is found by the name of the folder ([`remove_aside`]).

use parking_lot::RwLock;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a removal is tried again.
const REMOVAL_WAITS: Duration = Duration::from_secs(3);

/// The folders that were removed for good, by each name they are known by. An id is never used again.
static GONE: RwLock<BTreeSet<PathBuf>> = RwLock::new(BTreeSet::new());

/// Nothing makes `folder` again from now on, nor a folder in it.
pub(crate) fn retire(folder: &Path) {
    let mut gone = GONE.write();
    // before it is removed: the name it goes by once it was made
    if let Ok(real) = ish_data_plane::paths::canonicalize(folder) {
        gone.insert(real);
    }
    gone.insert(folder.to_path_buf());
}

/// `folder` may be made again: the session that was to be deleted stays.
pub(crate) fn restore(folder: &Path) {
    let mut gone = GONE.write();
    if let (Some(base), Some(name)) = (folder.parent(), folder.file_name()) {
        if let Ok(base) = ish_data_plane::paths::canonicalize(base) {
            gone.remove(&base.join(name));
        }
    }
    gone.remove(folder);
}

/// Make the folder `dir` with `make`, unless it was, or is in, one that was removed for good. A removal
/// that begins meanwhile waits until it is made, and removes it.
pub(crate) fn create(dir: &Path, make: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let gone = GONE.read();
    if !gone.is_empty() && dir.ancestors().any(|folder| gone.contains(folder)) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the session was deleted",
        ));
    }
    make()
}

/// Where `folder` is moved before it is emptied. No session's folder has such a name.
fn aside(folder: &Path) -> PathBuf {
    let mut name = folder.as_os_str().to_os_string();
    name.push("~gone");
    PathBuf::from(name)
}

/// Remove what an earlier removal of `folder`, which was cut short, had moved aside. Whether there was any.
pub(crate) fn remove_aside(folder: &Path) -> io::Result<bool> {
    let aside = aside(folder);
    if !fs::symlink_metadata(&aside).is_ok_and(|found| found.is_dir()) {
        return Ok(false);
    }
    remove_within(&aside, REMOVAL_WAITS, || {}).map(|()| true)
}

/// Remove `folder`, a real folder, and all that is in it. Links in it are not followed.
pub(crate) fn remove(folder: &Path) -> io::Result<()> {
    remove_aside(folder)?;
    let aside = aside(folder);
    match fs::rename(folder, &aside) {
        Ok(()) => remove_within(&aside, REMOVAL_WAITS, || {}),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        // Windows moves no folder in which a file is open
        Err(_) => remove_within(folder, REMOVAL_WAITS, || {}),
    }
}

/// Remove `folder` where it is; `emptied` runs each time between its emptying and its removal.
fn remove_within(folder: &Path, waits: Duration, mut emptied: impl FnMut()) -> io::Result<()> {
    let deadline = Instant::now() + waits;
    let mut wait = Duration::from_millis(1);
    loop {
        let removed = empty(folder).and_then(|()| {
            emptied();
            fs::remove_dir(folder)
        });
        match removed {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if passes(&error) && Instant::now() < deadline => {}
            done => return done,
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(50));
    }
}

fn empty(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let removed = match entry.file_type() {
            Ok(kind) if kind.is_dir() => fs::remove_dir_all(entry.path()),
            Ok(_) => fs::remove_file(entry.path()),
            Err(error) => Err(error),
        };
        match removed {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Whether the removal may work a moment later: something was made in the folder, or (Windows) a file in it
/// is still open.
fn passes(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::DirectoryNotEmpty {
        return true;
    }
    // ERROR_ACCESS_DENIED (also a file that goes once it is closed), ERROR_SHARING_VIOLATION
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_made_while_a_folder_is_removed_is_removed_too() {
        let base = tempfile::tempdir().unwrap();
        let folder = base.path().join("session");
        fs::create_dir_all(folder.join("jobs")).unwrap();
        fs::write(folder.join("jobs/bash-1.log"), "text").unwrap();
        let mut times = 0;
        remove_within(&folder, REMOVAL_WAITS, || {
            times += 1;
            if times <= 2 {
                fs::create_dir(folder.join("jobs")).unwrap();
                fs::write(folder.join(".ish-masked"), "s 4 bash-1.out\n").unwrap();
            }
        })
        .unwrap();
        assert_eq!((times, folder.exists()), (3, false));
        // one that is not there is no error
        remove(&folder).unwrap();
    }

    /// It is moved aside at once, and what a removal that was cut short left there goes with the next.
    #[test]
    fn a_folder_is_moved_aside_and_a_removal_cut_short_is_finished() {
        let base = tempfile::tempdir().unwrap();
        let folder = base.path().join("session");
        for left in [false, true] {
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("new"), "text").unwrap();
            if left {
                fs::create_dir(aside(&folder)).unwrap();
                fs::write(aside(&folder).join("old"), "text").unwrap();
            }
            remove(&folder).unwrap();
            assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
        }
        assert!(!remove_aside(&folder).unwrap());
        fs::create_dir_all(aside(&folder).join("jobs")).unwrap();
        assert!(remove_aside(&folder).unwrap());
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_that_is_filled_without_end_is_an_error() {
        let base = tempfile::tempdir().unwrap();
        let folder = base.path().join("session");
        fs::create_dir(&folder).unwrap();
        let fill = || fs::write(folder.join("more"), "text").unwrap();
        let error = remove_within(&folder, Duration::from_millis(20), fill).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
        assert!(folder.exists());
    }

    #[test]
    fn a_folder_removed_for_good_is_not_made_again() {
        let base = tempfile::tempdir().unwrap();
        let folder = base.path().join("session");
        let make = |dir: &Path| create(dir, || fs::create_dir_all(dir));
        make(&folder).unwrap();
        let real = fs::canonicalize(&folder).unwrap();
        retire(&folder);
        remove(&folder).unwrap();
        for name in [&folder, &real] {
            for dir in [name.clone(), name.join("jobs")] {
                assert_eq!(make(&dir).unwrap_err().kind(), io::ErrorKind::NotFound);
            }
        }
        assert!(!folder.exists());
        make(&base.path().join("session-2")).unwrap();
        // unless its session stays after all
        restore(&folder);
        make(&real).unwrap();
    }
}

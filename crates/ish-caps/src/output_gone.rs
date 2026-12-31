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
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a removal is tried again.
const REMOVAL_WAITS: Duration = Duration::from_secs(3);

/// How many names of removed folders are kept. Who could still make one was at work when it was removed.
const MAX_GONE: usize = 4096;

/// The folders that were removed for good, by each name they are known by, but for the oldest of many. An
/// id is never used again.
static GONE: RwLock<Gone> = RwLock::new(Gone {
    names: BTreeSet::new(),
    oldest: VecDeque::new(),
});

struct Gone {
    names: BTreeSet<PathBuf>,
    /// The same names, in the order they came.
    oldest: VecDeque<PathBuf>,
}

impl Gone {
    fn insert(&mut self, name: PathBuf) {
        if self.names.insert(name.clone()) {
            self.oldest.push_back(name);
        }
        while self.oldest.len() > MAX_GONE {
            let oldest = self.oldest.pop_front();
            oldest.map(|name| self.names.remove(&name));
        }
    }
}

/// The name `folder` is kept and looked up by. On Windows one folder has more spellings than that of its real
/// path: with `\\?\` before it, and in other letters.
fn known_as(folder: &Path) -> PathBuf {
    if !cfg!(windows) {
        return folder.to_path_buf();
    }
    let plain = ish_data_plane::paths::simplify_windows_verbatim_path(folder.to_path_buf());
    match plain.to_str() {
        Some(text) => PathBuf::from(text.to_lowercase()),
        None => plain,
    }
}

/// Nothing makes `folder` again from now on, nor a folder in it.
pub(crate) fn retire(folder: &Path) {
    let mut gone = GONE.write();
    // before it is removed: the name it goes by once it was made
    if let Ok(real) = ish_data_plane::paths::canonicalize(folder) {
        gone.insert(known_as(&real));
    }
    gone.insert(known_as(folder));
}

/// Make the folder `dir` with `make`, unless it was, or is in, one that was removed for good. A removal
/// that begins meanwhile waits until it is made, and removes it.
pub(crate) fn create(dir: &Path, make: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let gone = GONE.read();
    let is_gone = || {
        known_as(dir)
            .ancestors()
            .any(|folder| gone.names.contains(folder))
    };
    if !gone.names.is_empty() && is_gone() {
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
    let removed = remove_within(&aside, REMOVAL_WAITS, remove_all);
    crate::output_mask::forget_removed();
    removed.map(|()| true)
}

/// Remove `folder`, a real folder, and all that is in it. Links in it are not followed.
pub(crate) fn remove(folder: &Path) -> io::Result<()> {
    remove_by(folder, remove_all)
}

/// [`remove`], with `empty` to take a folder away once: for what has an order to keep.
pub(crate) fn remove_by(folder: &Path, empty: fn(&Path) -> io::Result<()>) -> io::Result<()> {
    remove_aside(folder)?;
    let move_aside = |from: &Path, to: &Path| fs::rename(from, to);
    let removed = remove_moved(folder, REMOVAL_WAITS, move_aside, empty);
    crate::output_mask::forget_removed();
    removed
}

/// Move `folder` aside with `rename` and take it away with `empty`. Windows moves no folder in which a file
/// is open: it is then emptied where it is, and moved before the next time, so that what writes into it by
/// its name does not keep it there.
fn remove_moved(
    folder: &Path,
    waits: Duration,
    mut rename: impl FnMut(&Path, &Path) -> io::Result<()>,
    empty: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let aside = aside(folder);
    let mut moved = false;
    remove_within(folder, waits, |folder| {
        if !moved {
            match rename(folder, &aside) {
                Ok(()) => moved = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(_) => {}
            }
        }
        empty(if moved { &aside } else { folder })
    })
}

/// Remove `folder` with all that is in it, once. A link in its place, whoever put it there and when, is
/// removed itself: nothing is looked up through it.
fn remove_all(folder: &Path) -> io::Result<()> {
    fs::remove_dir_all(folder)
}

/// Remove `folder` where it is with `remove`, again when something was made in it meanwhile.
fn remove_within(
    folder: &Path,
    waits: Duration,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let deadline = Instant::now() + waits;
    let mut wait = Duration::from_millis(1);
    loop {
        match remove(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if passes(&error) && Instant::now() < deadline => {}
            done => return done,
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(50));
    }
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
        remove_within(&folder, REMOVAL_WAITS, |folder| {
            times += 1;
            if times > 2 {
                return remove_all(folder);
            }
            // it was emptied, and is filled before it is removed itself
            remove_all(folder).unwrap();
            fs::create_dir_all(folder.join("jobs")).unwrap();
            fs::write(folder.join(".ish-masked"), "s 4 bash-1.out\n").unwrap();
            fs::remove_dir(folder)
        })
        .unwrap();
        assert_eq!((times, folder.exists()), (3, false));
        // one that is not there is no error
        remove(&folder).unwrap();
    }

    /// One that cannot be moved at once, as on Windows while a file in it is open, is moved when it can be:
    /// what writes into it by its name all the while does not keep it.
    #[test]
    fn a_folder_that_could_not_be_moved_at_once_is_moved_later() {
        let base = tempfile::tempdir().unwrap();
        let folder = base.path().join("session");
        fs::create_dir(&folder).unwrap();
        let mut tries = 0;
        let rename = |from: &Path, to: &Path| {
            tries += 1;
            if tries == 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        };
        remove_moved(&folder, REMOVAL_WAITS, rename, |emptied| {
            // a masking's marks, made by the folder's name before the folder itself goes
            if fs::write(folder.join(".ish-masked"), "s 4 bash-1.out\n").is_ok()
                && emptied == folder
            {
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
            remove_all(emptied)
        })
        .unwrap();
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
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
        fs::write(folder.join("more"), "text").unwrap();
        let fill = |folder: &Path| fs::remove_dir(folder);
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
        let mut names = vec![folder.clone(), real.clone()];
        if cfg!(windows) {
            names.push(
                ish_data_plane::paths::canonicalize(base.path())
                    .unwrap()
                    .join("SESSION"),
            );
        }
        for name in &names {
            for dir in [name.clone(), name.join("jobs")] {
                assert_eq!(make(&dir).unwrap_err().kind(), io::ErrorKind::NotFound);
            }
        }
        assert!(!folder.exists());
        make(&base.path().join("session-2")).unwrap();
    }

    /// Another program puts a link in the folder's place, before the removal or between two tries: what it
    /// leads to stays.
    #[test]
    fn a_link_in_the_place_of_the_folder_is_not_followed() {
        #[cfg(unix)]
        fn link(to: &Path, at: &Path) {
            std::os::unix::fs::symlink(to, at).unwrap();
        }
        #[cfg(windows)]
        fn link(to: &Path, at: &Path) {
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([at, to])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
        let base = tempfile::tempdir().unwrap();
        let precious = base.path().join("precious");
        fs::create_dir_all(precious.join("in")).unwrap();
        fs::write(precious.join("in/file"), "text").unwrap();
        let folder = base.path().join("session");
        link(&precious, &folder);
        remove(&folder).unwrap();
        fs::create_dir(&folder).unwrap();
        let mut swapped = false;
        remove_within(&folder, REMOVAL_WAITS, |folder| {
            if !std::mem::replace(&mut swapped, true) {
                fs::remove_dir(folder).unwrap();
                link(&precious, folder);
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
            remove_all(folder)
        })
        .unwrap();
        // nor one in it
        fs::create_dir(&folder).unwrap();
        link(&precious, &folder.join("inside"));
        remove(&folder).unwrap();
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 1);
        assert!(precious.join("in/file").exists());
    }

    #[test]
    fn the_oldest_names_of_many_removed_folders_are_let_go() {
        let mut gone = Gone {
            names: BTreeSet::new(),
            oldest: VecDeque::new(),
        };
        let name = |n: usize| PathBuf::from(n.to_string());
        (0..MAX_GONE + 2).for_each(|n| gone.insert(name(n)));
        gone.insert(name(MAX_GONE));
        assert_eq!((gone.names.len(), gone.oldest.len()), (MAX_GONE, MAX_GONE));
        assert!(!gone.names.contains(&name(1)) && gone.names.contains(&name(2)));
    }
}

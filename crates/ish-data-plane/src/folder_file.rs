//! Files read from a folder that somebody else may have filled, a cloned repository among them: only a regular
//! file, opened without a wait, and for a file of the folder only one that links do not lead out of it.

use crate::paths::{canonicalize, link_to_network_path, strip_canonical_prefix};
use std::fmt;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::Path;

/// Why a file is not read. The text names neither what the file holds nor where a link leads.
#[derive(Debug)]
pub enum Unread {
    /// Nothing is there.
    Absent,
    /// A link that leads to no file.
    NoTarget,
    /// A link, the file's or one of a folder above it, that leads out of the folder.
    Outside,
    /// A folder, a pipe or another thing that is no regular file.
    NotRegular,
    Failed(io::ErrorKind),
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unread::Absent => f.write_str("there is no such file"),
            Unread::NoTarget => f.write_str("it is a link that leads to no file"),
            Unread::Outside => f.write_str("it is a link that leads out of the folder"),
            Unread::NotRegular => f.write_str("it is not a regular file"),
            Unread::Failed(kind) => write!(f, "it cannot be read: {kind}"),
        }
    }
}

impl From<io::Error> for Unread {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Unread::Absent,
            kind => Unread::Failed(kind),
        }
    }
}

fn regular(metadata: &Metadata) -> Result<(), Unread> {
    if metadata.is_file() {
        Ok(())
    } else {
        Err(Unread::NotRegular)
    }
}

/// Opens the regular file at `path`, links followed, without waiting for a pipe or a device. What it is is told
/// from the opened file, so nothing put in its place in between is taken for it.
pub fn open_regular(path: &Path) -> Result<File, Unread> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    // Elsewhere opening a pipe or a device can act on it: looked at first.
    #[cfg(not(unix))]
    regular(&std::fs::metadata(path)?)?;
    let file = options.open(path)?;
    regular(&file.metadata()?)?;
    Ok(file)
}

/// Opens the regular file that `name`, from `folder`, stands for, when it lies in `folder` once every link on the
/// way is resolved. The open goes through a handle on the folder, which refuses every part that leads outside it,
/// so a link put in place after the path was resolved is refused too.
pub fn open_in(folder: &Path, name: &Path) -> Result<File, Unread> {
    let root = canonicalize(folder)?;
    let path = folder.join(name);
    // Before anything is looked up: on Windows a look at a network path contacts the server it names.
    if cfg!(windows) && link_to_network_path(&path, &root).is_some() {
        return Err(Unread::Outside);
    }
    let real = canonicalize(&path).map_err(|error| {
        let linked = || std::fs::symlink_metadata(&path).is_ok_and(|at| at.is_symlink());
        match Unread::from(error) {
            Unread::Absent if linked() => Unread::NoTarget,
            why => why,
        }
    })?;
    let relative = strip_canonical_prefix(&real, &root).ok_or(Unread::Outside)?;
    // (the folder itself has no name in it)
    if relative.as_os_str().is_empty() {
        return Err(Unread::NotRegular);
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let root = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
    #[cfg(not(unix))]
    if !root.metadata(relative)?.is_file() {
        return Err(Unread::NotRegular);
    }
    let file = match root.open_with(relative, &options) {
        Ok(file) => file.into_std(),
        // A socket cannot be opened at all.
        Err(error) => {
            return Err(match root.symlink_metadata(relative) {
                Ok(there) if !there.is_file() && !there.is_symlink() => Unread::NotRegular,
                _ => error.into(),
            })
        }
    };
    regular(&file.metadata()?)?;
    Ok(file)
}

/// The first `most` bytes of the file [`open_in`] opens, and whether there is more of it.
pub fn read_in(folder: &Path, name: &Path, most: usize) -> Result<(Vec<u8>, bool), Unread> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(most).unwrap_or(u64::MAX).saturating_add(1);
    open_in(folder, name)?.take(limit).read_to_end(&mut bytes)?;
    let more = bytes.len() > most;
    bytes.truncate(most);
    Ok((bytes, more))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    #[test]
    fn a_file_is_read_only_when_it_is_a_regular_file_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(dir.path().join("outside"), "outside").unwrap();
        std::fs::write(folder.join("sub/file"), "inside").unwrap();
        symlink("sub/file", folder.join("relative")).unwrap();
        symlink(folder.join("sub/file"), folder.join("absolute")).unwrap();
        symlink("sub", folder.join("linked")).unwrap();
        symlink("../outside", folder.join("out")).unwrap();
        symlink("..", folder.join("up")).unwrap();
        symlink("nothing", folder.join("dangling")).unwrap();
        symlink("circle", folder.join("circle")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(folder.join("socket")).unwrap();
        let read = |name: &str| read_in(&folder, &PathBuf::from(name), 4);
        for name in [
            "sub/file",
            "relative",
            "absolute",
            "linked/file",
            "up/folder/relative",
        ] {
            assert_eq!(read(name).unwrap(), (b"insi".to_vec(), true), "{name}");
        }
        assert!(matches!(read("none"), Err(Unread::Absent)));
        assert!(matches!(read("sub/file/none"), Err(Unread::Absent)));
        assert!(matches!(read("out"), Err(Unread::Outside)));
        assert!(matches!(read("up/outside"), Err(Unread::Outside)));
        assert!(matches!(read("dangling"), Err(Unread::NoTarget)));
        assert!(matches!(read("circle"), Err(Unread::Failed(_))));
        for name in ["sub", "linked", "socket", "."] {
            assert!(matches!(read(name), Err(Unread::NotRegular)), "{name}");
        }
    }
}

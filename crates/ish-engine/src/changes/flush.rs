//! Writing to the disk. A plain flush hands a file to the drive, which may still hold it in its
//! own cache; a full flush also empties that cache, and with it everything the drive was handed
//! before. Where the system has one call for both they are the same.

use super::hooks;
use std::fs::File;
use std::io;
use std::path::Path;

/// Hands what was written to the drive.
pub(crate) fn plain(file: &File, path: &Path) -> io::Result<()> {
    hooks::event("fsync", path);
    fsync(file)
}

#[cfg(target_os = "macos")]
fn fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // `sync_all` is the full flush here
    // SAFETY: the descriptor is open while the file is borrowed.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn fsync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Puts what was written, and all the drive was handed before it, on the disk.
pub(crate) fn full(file: &File, path: &Path) -> io::Result<()> {
    hooks::event("full", path);
    // a file system may know the plain flush only
    file.sync_all().or_else(|_| fsync(file))
}

/// [`plain`] for a folder: the names in it. Windows has no such call; its renames ask for it.
pub(crate) fn plain_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        plain(&File::open(path)?, path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// [`full`] for a folder. On Windows the flush of each file is a full one already.
pub(crate) fn full_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        full(&File::open(path)?, path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

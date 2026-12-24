//! A file named by the folder that holds it, which was opened once: whatever happens to the
//! folders above it afterwards, every step is about the same file.

#[cfg(unix)]
use super::flush;
use super::scan::Seen;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// What a name stands for; a link is not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
    /// Windows: `true` for a link to a folder.
    Link(bool),
    Other,
}

impl Kind {
    pub(crate) fn of(found: &std::fs::Metadata) -> Self {
        let kind = found.file_type();
        #[cfg(windows)]
        let folder = std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind);
        #[cfg(not(windows))]
        let folder = false;
        if kind.is_symlink() {
            Kind::Link(folder)
        } else if kind.is_dir() {
            Kind::Folder
        } else if kind.is_file() {
            Kind::File
        } else {
            Kind::Other
        }
    }
}

/// An open folder.
pub(crate) struct Folder {
    #[cfg(unix)]
    file: File,
    /// While it is open no one can rename or remove it, nor a folder above it.
    #[cfg(windows)]
    _file: File,
    #[cfg(unix)]
    path: PathBuf,
}

/// A name in an open folder, or a whole path.
pub(crate) struct Spot<'a> {
    #[cfg_attr(not(unix), allow(dead_code))]
    folder: Option<&'a Folder>,
    pub(crate) path: PathBuf,
}

#[cfg(unix)]
mod sys {
    use super::*;
    use std::ffi::{CString, OsStr};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    pub(super) fn text(name: &OsStr) -> io::Result<CString> {
        Ok(CString::new(name.as_bytes())?)
    }

    pub(super) fn open(at: RawFd, name: &OsStr, flags: i32, mode: u32) -> io::Result<File> {
        let name = text(name)?;
        // SAFETY: a NUL-terminated name that outlives the call.
        let fd = unsafe {
            libc::openat(
                at,
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call just made it, and nothing else owns it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// The folder `name` in `at`. To lead further it need not be readable.
    pub(super) fn folder(at: RawFd, name: &OsStr, last: bool) -> io::Result<File> {
        let read = || open(at, name, libc::O_RDONLY | libc::O_DIRECTORY, 0);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let path = || open(at, name, libc::O_PATH | libc::O_DIRECTORY, 0);
            if last {
                read().or_else(|_| path())
            } else {
                path()
            }
        }
        #[cfg(target_os = "macos")]
        {
            let search = || open(at, name, libc::O_SEARCH, 0);
            if last {
                read().or_else(|_| search())
            } else {
                search()
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            let _ = last;
            read()
        }
    }

    pub(super) fn done(result: i32) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn stat(at: RawFd, name: &OsStr) -> io::Result<libc::stat> {
        let name = text(name)?;
        let mut found = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: a NUL-terminated name and room for the answer, both outliving the call.
        done(unsafe {
            libc::fstatat(
                at,
                name.as_ptr(),
                found.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        // SAFETY: zeroed is a valid value, and the call filled it.
        Ok(unsafe { found.assume_init() })
    }

    impl Folder {
        /// Opens the folder at the absolute `path`, none of whose parts may be a link. `make`:
        /// the parts that are not there are made.
        pub(super) fn walk(path: &Path, make: bool) -> io::Result<Folder> {
            let mut parts = path.components().peekable();
            if parts.next() != Some(std::path::Component::RootDir) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut file = folder(libc::AT_FDCWD, OsStr::new("/"), parts.peek().is_none())?;
            while let Some(part) = parts.next() {
                let (at, name) = (file.as_raw_fd(), part.as_os_str());
                let last = parts.peek().is_none();
                file = match folder(at, name, last) {
                    Err(error) if make && error.kind() == io::ErrorKind::NotFound => {
                        let text = text(name)?;
                        // SAFETY: a NUL-terminated name that outlives the call.
                        match done(unsafe { libc::mkdirat(at, text.as_ptr(), 0o777) }) {
                            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                                return Err(error);
                            }
                            _ => folder(at, name, last)?,
                        }
                    }
                    other => other?,
                };
            }
            Ok(Folder {
                file,
                path: path.to_path_buf(),
            })
        }

        /// Whether the folder's path still leads to it.
        pub(crate) fn in_place(&self) -> bool {
            use std::os::unix::fs::MetadataExt;
            let there = std::fs::symlink_metadata(&self.path);
            let own = self.file.metadata();
            matches!((there, own), (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino())
        }

        /// Hands the names in it to the drive.
        pub(crate) fn sync(&self) {
            let _ = flush::plain(&self.file, &self.path);
        }

        /// Puts all its drive was handed on the disk.
        pub(crate) fn full_flush(&self) -> io::Result<()> {
            flush::full(&self.file, &self.path)
        }

        /// The device it is on, where the system names it.
        pub(crate) fn device(&self) -> Option<u64> {
            use std::os::unix::fs::MetadataExt;
            self.file.metadata().ok().map(|found| found.dev())
        }
    }

    impl Spot<'_> {
        /// The open folder and the name in it, or the whole path.
        pub(super) fn at(&self) -> (RawFd, &OsStr) {
            match (self.folder, self.path.file_name()) {
                (Some(folder), Some(name)) => (folder.file.as_raw_fd(), name),
                _ => (libc::AT_FDCWD, self.path.as_os_str()),
            }
        }
    }
}

#[cfg(not(unix))]
impl Folder {
    fn walk(path: &Path, make: bool) -> io::Result<Folder> {
        if make && std::fs::symlink_metadata(path).is_err() {
            // the folder above is held meanwhile: no link takes its place
            let above = path.parent().ok_or(io::ErrorKind::NotFound)?;
            let _above = Self::walk(above, true)?;
            match std::fs::create_dir(path) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // FILE_SHARE_READ | FILE_SHARE_WRITE, and not FILE_SHARE_DELETE;
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(3).custom_flags(0x0220_0000);
        }
        let _file = options.open(path).map_err(|error| {
            // Windows says so of a path below a file too
            let mut above = path.ancestors().skip(1);
            let there = above.find_map(|above| std::fs::metadata(above).ok());
            match there {
                Some(there) if !there.is_dir() => io::ErrorKind::NotADirectory.into(),
                _ => error,
            }
        })?;
        // it opens a file as well
        if !_file.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        // looked at once it is held: from now on it stays so
        if !super::paths::unlinked(path) {
            return Err(io::Error::other("it is a link now"));
        }
        Ok(Folder {
            #[cfg(windows)]
            _file,
        })
    }

    /// It is held where it is.
    pub(crate) fn in_place(&self) -> bool {
        true
    }

    /// Renames ask for it themselves, and the flush of each file is a full one.
    pub(crate) fn sync(&self) {}

    pub(crate) fn full_flush(&self) -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn device(&self) -> Option<u64> {
        None
    }
}

impl Folder {
    /// The folder at `path`, reached without following a link.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Self::walk(path, false)
    }

    /// As [`Self::open`]; what is missing of it is made.
    pub(crate) fn make(path: &Path) -> io::Result<Self> {
        Self::walk(path, true)
    }

    /// The file at `path`, whose folder this is.
    pub(crate) fn spot(&self, path: &Path) -> Spot<'_> {
        Spot {
            folder: Some(self),
            path: path.to_path_buf(),
        }
    }
}

impl Spot<'_> {
    /// The file a path leads to when each step is made.
    pub(crate) fn at_path(path: &Path) -> Spot<'static> {
        Spot {
            folder: None,
            path: path.to_path_buf(),
        }
    }

    pub(crate) fn kind(&self) -> io::Result<(Kind, Seen)> {
        #[cfg(unix)]
        if self.folder.is_some() {
            let (at, name) = self.at();
            let found = sys::stat(at, name)?;
            let kind = match found.st_mode & libc::S_IFMT {
                libc::S_IFREG => Kind::File,
                libc::S_IFDIR => Kind::Folder,
                libc::S_IFLNK => Kind::Link(false),
                _ => Kind::Other,
            };
            return Ok((kind, Seen::of_stat(&found)));
        }
        Seen::at(&self.path)
    }

    /// Opens the file to read it, without following a link and without waiting for a pipe.
    pub(crate) fn open(&self) -> io::Result<File> {
        #[cfg(unix)]
        {
            let (at, name) = self.at();
            sys::open(at, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
        }
        #[cfg(not(unix))]
        File::open(&self.path)
    }

    /// Makes the file, for its owner alone, and opens it to write.
    pub(crate) fn create(&self) -> io::Result<File> {
        #[cfg(unix)]
        {
            let (at, name) = self.at();
            let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
            sys::open(at, name, flags, 0o600)
        }
        #[cfg(not(unix))]
        {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            // GENERIC_READ | GENERIC_WRITE | WRITE_DAC | WRITE_OWNER
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, 0xC00C_0000);
            options.open(&self.path)
        }
    }

    pub(crate) fn read_link(&self) -> io::Result<PathBuf> {
        #[cfg(unix)]
        if self.folder.is_some() {
            use std::os::unix::ffi::OsStringExt;
            let (at, name) = self.at();
            let name = sys::text(name)?;
            let mut target = vec![0u8; 4096];
            loop {
                // SAFETY: a NUL-terminated name and `target.len()` bytes of room.
                let length = unsafe {
                    libc::readlinkat(
                        at,
                        name.as_ptr(),
                        target.as_mut_ptr().cast(),
                        target.len() as _,
                    )
                };
                let length = usize::try_from(length).map_err(|_| io::Error::last_os_error())?;
                if length < target.len() {
                    target.truncate(length);
                    return Ok(std::ffi::OsString::from_vec(target).into());
                }
                target.resize(target.len() * 2, 0);
            }
        }
        std::fs::read_link(&self.path)
    }

    /// Makes a link; `folder`: to a folder, which Windows tells apart.
    pub(crate) fn make_link(&self, target: &Path, folder: bool) -> io::Result<()> {
        #[cfg(unix)]
        {
            let _ = folder;
            let (at, name) = self.at();
            let (target, name) = (sys::text(target.as_os_str())?, sys::text(name)?);
            // SAFETY: two NUL-terminated texts that outlive the call.
            sys::done(unsafe { libc::symlinkat(target.as_ptr(), at, name.as_ptr()) })
        }
        #[cfg(windows)]
        {
            if folder {
                std::os::windows::fs::symlink_dir(target, &self.path)
            } else {
                std::os::windows::fs::symlink_file(target, &self.path)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, folder);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Removes the file or link; an error is of no use to the caller.
    pub(crate) fn discard(&self) {
        #[cfg(unix)]
        {
            let (at, name) = self.at();
            if let Ok(name) = sys::text(name) {
                // SAFETY: a NUL-terminated name that outlives the call.
                let _ = unsafe { libc::unlinkat(at, name.as_ptr(), 0) };
            }
        }
        #[cfg(not(unix))]
        {
            let path = &self.path;
            #[cfg(windows)]
            if let Ok(found) = std::fs::symlink_metadata(path) {
                use std::os::windows::fs::FileTypeExt;
                if found.file_type().is_symlink_dir() {
                    let _ = std::fs::remove_dir(path);
                    return;
                }
                let mut permissions = found.permissions();
                if permissions.readonly() {
                    // Windows only, where clearing the flag opens the file to no one else.
                    #[allow(clippy::permissions_set_readonly_false)]
                    permissions.set_readonly(false);
                    let _ = std::fs::set_permissions(path, permissions);
                }
            }
            let _ = std::fs::remove_file(path);
        }
    }

    /// `Ok(false)`: the system or the file system has no such rename.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    fn rename_with(&self, to: &Spot, flags: u32) -> io::Result<bool> {
        #[cfg(test)]
        if hooks::WITHOUT_EXCHANGE.get() && flags == 2 || hooks::WITHOUT_SAFE_RENAME.get() {
            return Ok(false);
        }
        let ((from_at, from), (to_at, to)) = (self.at(), to.at());
        let (from, to) = (sys::text(from)?, sys::text(to)?);
        // SAFETY: two NUL-terminated names that outlive the call.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let done = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                from_at,
                from.as_ptr(),
                to_at,
                to.as_ptr(),
                flags,
            )
        };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let done = unsafe { libc::renameatx_np(from_at, from.as_ptr(), to_at, to.as_ptr(), flags) };
        if done == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP) => Ok(false),
            _ => Err(error),
        }
    }

    /// Exchanges two files in one step; `Ok(false)` where that is not possible.
    pub(crate) fn exchange(&self, other: &Spot) -> io::Result<bool> {
        // RENAME_EXCHANGE, RENAME_SWAP
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        {
            let done = self.rename_with(other, 2)?;
            if done {
                super::hooks::event("rename", &other.path);
            }
            Ok(done)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            let _ = other;
            Ok(false)
        }
    }

    /// Renames the file to a name nothing has; an error when something has it, and
    /// [`io::ErrorKind::Unsupported`] where the file system cannot promise that.
    pub(crate) fn rename_new(&self, to: &Spot) -> io::Result<()> {
        self.renamed_new(to)?;
        super::hooks::event("rename", &to.path);
        Ok(())
    }

    fn renamed_new(&self, to: &Spot) -> io::Result<()> {
        // RENAME_NOREPLACE
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if self.rename_with(to, 1)? {
            return Ok(());
        }
        // RENAME_EXCL
        #[cfg(target_os = "macos")]
        if self.rename_with(to, 4)? {
            return Ok(());
        }
        #[cfg(unix)]
        {
            // a second name fails when the name is taken, whatever the system
            self.second_name(to).map_err(|error| {
                match error.raw_os_error() {
                    // Linux says EPERM where the file system has no hard links
                    Some(libc::EPERM | libc::ENOSYS | libc::EINVAL | libc::ENOTSUP) => {
                        io::Error::new(
                            io::ErrorKind::Unsupported,
                            "the file system of this folder cannot replace a file without the risk of losing what someone else writes at that moment",
                        )
                    }
                    _ => error,
                }
            })?;
            let (at, name) = self.at();
            let name = sys::text(name)?;
            // SAFETY: a NUL-terminated name that outlives the call.
            sys::done(unsafe { libc::unlinkat(at, name.as_ptr(), 0) })
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            extern "system" {
                fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
            }
            let wide = |path: &Path| -> Vec<u16> {
                path.as_os_str().encode_wide().chain(Some(0)).collect()
            };
            let (from, to) = (wide(&self.path), wide(&to.path));
            // MOVEFILE_WRITE_THROUGH, and not MOVEFILE_REPLACE_EXISTING.
            // SAFETY: two NUL-terminated paths that outlive the call.
            if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 8) } != 0 {
                return Ok(());
            }
            Err(io::Error::last_os_error())
        }
        #[cfg(not(any(unix, windows)))]
        {
            std::fs::hard_link(&self.path, &to.path)?;
            std::fs::remove_file(&self.path)
        }
    }

    #[cfg(unix)]
    fn second_name(&self, to: &Spot) -> io::Result<()> {
        #[cfg(test)]
        if hooks::WITHOUT_SAFE_RENAME.get() {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let ((from_at, from), (to_at, to)) = (self.at(), to.at());
        let (from, to) = (sys::text(from)?, sys::text(to)?);
        // SAFETY: two NUL-terminated names that outlive the call.
        sys::done(unsafe { libc::linkat(from_at, from.as_ptr(), to_at, to.as_ptr(), 0) })
    }
}

#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static WITHOUT_EXCHANGE: Cell<bool> = const { Cell::new(false) };
        /// The file system has neither renames that replace nothing nor hard links.
        pub(crate) static WITHOUT_SAFE_RENAME: Cell<bool> = const { Cell::new(false) };
    }
}

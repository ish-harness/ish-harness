//! Owner-only files and folders for stores that hold conversation data (prompts, tool output, history),
//! and the one reader of store paths (a plain path or a SQLite `file:` URI).
//!
//! Unix: a database file is created with mode 0600 *before* SQLite opens it, so there is no moment when
//! another user can read it; SQLite gives the `-wal` and `-shm` files the mode of the database file.
//! A database that already exists is tightened (group and other bits removed, never widened), and so are
//! `-wal`/`-shm` files left by an earlier version. Only regular files of the current user are tightened,
//! and never through a symbolic link. A folder is made 0700 only when ish creates it: the mode of a folder
//! that already exists is never changed, since a store may be pointed at a project folder or at the home
//! folder.
//!
//! A store path may be a plain path or a SQLite `file:` URI; both name the same kind of file, found with
//! [`database_file`]. A folder, a link to a folder or to a missing file, and a special file are refused
//! as a database path on every platform. A URI that forbids creating the file (`mode=rw`, `mode=ro`,
//! `immutable=1`) never gets it, or its folder, created; one that only reads leaves the file's mode alone.
//!
//! Windows: new files and folders inherit the ACL of the user profile folder they are created in, which
//! grants access to the owner, administrators and SYSTEM only. No mode is changed there.

use crate::types::Warning;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// What opening a store path does to its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    /// Creates a missing file (a plain path, `mode=rwc`, or no `mode`).
    Create,
    /// Opens an existing file only (`mode=rw`).
    Existing,
    /// Only reads an existing file (`mode=ro`, `immutable=1`).
    ReadOnly,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// The file a store path names, as SQLite opens it: a `file:` URI is read as SQLite reads it (an empty or
/// `localhost` authority, percent escapes decoded, the query and fragment dropped), any other path is the
/// file itself. `None` for an in-memory or temporary store (`:memory:`, an empty path, `file::memory:`,
/// `mode=memory`, `vfs=memdb`).
pub fn database_file(path: &Path) -> io::Result<Option<PathBuf>> {
    Ok(database_target(path)?.map(|(file, _)| file))
}

fn database_target(path: &Path) -> io::Result<Option<(PathBuf, Access)>> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() || bytes == b":memory:" {
        return Ok(None);
    }
    match bytes.strip_prefix(b"file:") {
        Some(rest) => uri_target(rest),
        None => Ok(Some((path.to_path_buf(), Access::Create))),
    }
}

/// `path` with a leading `~` replaced by `home`; an error when there is no home folder to replace it with.
pub fn expand_home(path: &Path, home: Option<PathBuf>) -> Result<PathBuf, String> {
    match path.strip_prefix("~") {
        // `HOME=""` names no home folder: `~` would be the current one.
        Ok(relative) => home
            .filter(|home| !home.as_os_str().is_empty())
            .map(|home| home.join(relative))
            .ok_or_else(|| {
                format!(
                    "cannot expand '~' in the path '{}': home directory unavailable",
                    path.display()
                )
            }),
        Err(_) => Ok(path.to_path_buf()),
    }
}

/// The text before and after the first `separator` (all of it, and nothing, when there is none).
fn split_at_byte(text: &[u8], separator: u8) -> (&[u8], &[u8]) {
    match text.iter().position(|byte| *byte == separator) {
        Some(at) => (&text[..at], &text[at + 1..]),
        None => (text, &[]),
    }
}

/// The file the SQLite URI `file:<rest>` names, and what opening it does.
fn uri_target(rest: &[u8]) -> io::Result<Option<(PathBuf, Access)>> {
    let (rest, _fragment) = split_at_byte(rest, b'#');
    let (path, query) = split_at_byte(rest, b'?');
    let path = match path.strip_prefix(b"//") {
        Some(after) => {
            let slash = after.iter().position(|byte| *byte == b'/');
            let (authority, path) = after.split_at(slash.unwrap_or(after.len()));
            if !authority.is_empty() && authority != b"localhost" {
                return Err(invalid(format!(
                    "invalid uri authority: {}",
                    String::from_utf8_lossy(authority)
                )));
            }
            path
        }
        None => path,
    };
    // As in SQLite: the last `mode` and `vfs` decide, a later `mode` cannot allow more than the one before
    // it, and the first `immutable` counts.
    const RO: u8 = 1;
    const RW: u8 = 2;
    const RWC: u8 = 6;
    const MEMORY: u8 = 0x80;
    let (mut mode, mut vfs, mut immutable) = (RWC, None, None);
    for pair in query.split(|byte| *byte == b'&') {
        let (key, value) = split_at_byte(pair, b'=');
        let value = percent_decode(value);
        match percent_decode(key).as_slice() {
            b"mode" => {
                let refused =
                    |what: &str| invalid(format!("{what}: {}", String::from_utf8_lossy(&value)));
                let next = match value.as_slice() {
                    b"ro" => RO,
                    b"rw" => RW,
                    b"rwc" => RWC,
                    b"memory" => MEMORY,
                    _ => return Err(refused("no such access mode")),
                };
                if next != MEMORY && next > mode {
                    return Err(refused("access mode not allowed"));
                }
                mode = next;
            }
            b"vfs" => vfs = Some(value),
            b"immutable" if immutable.is_none() => immutable = Some(uri_boolean(&value)),
            _ => {}
        }
    }
    if mode == MEMORY || vfs.as_deref() == Some(b"memdb") {
        return Ok(None);
    }
    let path = percent_decode(path);
    if path.is_empty() || path == b":memory:" {
        return Ok(None);
    }
    // `file:///C:/x` names `C:/x` on Windows.
    #[cfg(windows)]
    let path = match path.as_slice() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => path[1..].to_vec(),
        _ => path,
    };
    let access = match mode {
        _ if immutable == Some(true) => Access::ReadOnly,
        RO => Access::ReadOnly,
        RW => Access::Existing,
        _ => Access::Create,
    };
    Ok(Some((path_of_bytes(path)?.into(), access)))
}

/// A URI parameter read as SQLite reads a boolean.
fn uri_boolean(value: &[u8]) -> bool {
    if value.first().is_some_and(u8::is_ascii_digit) {
        return value
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .any(|byte| *byte != b'0');
    }
    [&b"on"[..], b"yes", b"true"]
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word))
}

/// The file name those bytes spell: any bytes on Unix, UTF-8 only elsewhere.
#[cfg(unix)]
fn path_of_bytes(bytes: Vec<u8>) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_of_bytes(bytes: Vec<u8>) -> io::Result<OsString> {
    String::from_utf8(bytes)
        .map(OsString::from)
        .map_err(|error| {
            invalid(format!(
                "the database URI does not name a UTF-8 path: {}",
                String::from_utf8_lossy(error.as_bytes())
            ))
        })
}

/// `text` with `%XX` escapes decoded as SQLite decodes them: an incomplete escape is kept as written, and
/// `%00` ends the text.
fn percent_decode(text: &[u8]) -> Vec<u8> {
    let hex = |byte: u8| (byte as char).to_digit(16);
    let mut out = Vec::with_capacity(text.len());
    let mut index = 0;
    while let Some(&byte) = text.get(index) {
        let escape = (byte == b'%')
            .then(|| {
                let high = hex(*text.get(index + 1)?)?;
                let low = hex(*text.get(index + 2)?)?;
                Some((high * 16 + low) as u8)
            })
            .flatten();
        match escape {
            Some(0) => break,
            Some(decoded) => {
                out.push(decoded);
                index += 3;
            }
            None => {
                out.push(byte);
                index += 1;
            }
        }
    }
    out
}

/// Create the missing folders that hold the database file of the store path `path` (see
/// [`database_file`]) with [`create_private_dir_all`]. Nothing for an in-memory store or for a URI that
/// forbids creating the file.
pub fn create_database_parent(path: &Path) -> io::Result<()> {
    let Some((file, Access::Create)) = database_target(path)? else {
        return Ok(());
    };
    match file.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        Some(parent) => create_private_dir_all(parent),
        None => Ok(()),
    }
}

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

/// Make the database file of the store path `path` (a plain path or a `file:` URI, see [`database_file`])
/// readable by the owner only. Call before opening the database.
///
/// * On Unix a file that does not exist is created empty with mode 0600 and nothing else is done to it;
///   that is a hard guarantee, and on a filesystem without modes the creation still succeeds. Elsewhere
///   it is left for SQLite to create, in a folder whose access list it inherits. When the URI forbids creating it, the missing file is an error, so a mistyped path never opens a new empty store.
/// * A regular file that exists, and its `-wal`/`-shm`, are tightened on a best-effort basis (group and
///   other bits removed). A store that opened before must keep opening on a FAT/exFAT volume, a read-only
///   or network filesystem, or a file owned by another user, where the mode cannot be changed: that is not
///   an error. The returned warning (code `store_not_private`) says what could not be tightened (`None`
///   when nothing went wrong); the store reports it to its caller. A symbolic link to a file is not
///   followed: its target keeps its mode and the warning says so. A URI that only reads the file changes no mode.
/// * A folder, a symbolic link to a folder or to a missing file (SQLite would create the database through
///   the link with the default mode), and a special file are errors; their modes are never changed.
///
/// An in-memory store has no file and is left alone.
pub fn prepare_private_database(path: &Path) -> io::Result<Option<Warning>> {
    let Some((file, access)) = database_target(path)? else {
        return Ok(None);
    };
    if access != Access::Create {
        refuse_non_file(&file)?;
        // An error for a missing file; a link was followed above.
        if let Err(error) = std::fs::metadata(&file) {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "the database {} cannot be opened and its URI does not allow creating it: {error}",
                    file.display()
                ),
            ));
        }
        if access == Access::ReadOnly {
            return Ok(None);
        }
    }
    #[cfg(unix)]
    {
        prepare_with(&file, access, current_user(), &Entry::chmod)
    }
    #[cfg(not(unix))]
    {
        refuse_non_file(&file)?;
        Ok(None)
    }
}

/// An error when the existing `path` cannot be a database file: a folder, a link to a folder or to a
/// missing file, or a special file. A missing path, a regular file and a link to one are fine.
fn refuse_non_file(path: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let target = if meta.file_type().is_symlink() {
        match std::fs::metadata(path) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "the database path {} is a symbolic link to a missing file; create the file or use the path of the file itself",
                        path.display()
                    ),
                ))
            }
            Err(error) => return Err(error),
        }
    } else {
        meta
    };
    if target.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!(
                "the database path {} is a folder; give the path of a database file",
                path.display()
            ),
        ));
    }
    if !target.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the database path {} is not a regular file", path.display()),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn current_user() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn prepare_with(
    path: &Path,
    access: Access,
    user: u32,
    chmod: &dyn Fn(&Entry, u32) -> io::Result<()>,
) -> io::Result<Option<Warning>> {
    use std::os::unix::fs::OpenOptionsExt;
    if access == Access::Create {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => return Ok(None),
            // Also a folder, a special file or a link (even a dangling one: `O_EXCL` does not follow it).
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => refuse_non_file(path)?,
            Err(error) => return Err(error),
        }
    }
    let warnings: Vec<String> = [
        path.to_path_buf(),
        sibling(path, "-wal"),
        sibling(path, "-shm"),
    ]
    .iter()
    .filter_map(|file| tighten(file, user, chmod))
    .collect();
    Ok((!warnings.is_empty()).then(|| Warning::new("store_not_private", warnings.join("; "))))
}

#[cfg(unix)]
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// The file at a path, looked at and changed without following a symbolic link put there in between, and
/// without an ordinary descriptor: closing one would drop the locks SQLite holds on the same file for
/// another store of this process.
#[cfg(any(target_os = "linux", target_os = "android"))]
struct Entry(std::fs::File);

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Entry {
    fn open(path: &Path) -> io::Result<Entry> {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // An `O_PATH` descriptor names the file itself and takes no part in its locks. `OpenOptions::custom_flags`
        // would drop the flag with musl, where it is one of the bits of `O_ACCMODE`.
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `path` is a NUL-terminated string that outlives the call; the descriptor is new and this entry's.
        unsafe {
            match libc::open(path.as_ptr(), flags) {
                fd if fd < 0 => Err(io::Error::last_os_error()),
                fd => Ok(Entry(std::fs::File::from_raw_fd(fd))),
            }
        }
    }

    fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.0.metadata()
    }

    fn chmod(&self, mode: u32) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        // `fchmod` refuses an `O_PATH` descriptor; its /proc entry leads to the same file.
        std::fs::set_permissions(
            format!("/proc/self/fd/{}", self.0.as_raw_fd()),
            std::fs::Permissions::from_mode(mode),
        )
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
struct Entry(PathBuf);

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
impl Entry {
    fn open(path: &Path) -> io::Result<Entry> {
        Ok(Entry(path.to_path_buf()))
    }

    fn metadata(&self) -> io::Result<std::fs::Metadata> {
        std::fs::symlink_metadata(&self.0)
    }

    fn chmod(&self, mode: u32) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(self.0.as_os_str().as_bytes())?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        let changed = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                path.as_ptr(),
                mode as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if changed == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Remove group and other permissions from an existing regular file of `user` (never through a link); a
/// missing file is fine. Failing to do so is a warning, not an error.
#[cfg(unix)]
fn tighten(
    path: &Path,
    user: u32,
    chmod: &dyn Fn(&Entry, u32) -> io::Result<()>,
) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let found = Entry::open(path).and_then(|entry| Ok((entry.metadata()?, entry)));
    let (meta, entry) = match found {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            return Some(format!(
                "could not check the mode of {}: {error}",
                path.display()
            ))
        }
    };
    if !meta.file_type().is_file() {
        // A link is not followed and anything else is not ish's file: neither is changed.
        return Some(format!(
            "{} is not a regular file; its mode was left as it is",
            path.display()
        ));
    }
    if meta.uid() != user {
        return Some(format!(
            "{} belongs to another user (uid {}), who can read it; its mode was left as it is",
            path.display(),
            meta.uid()
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 == 0 {
        return None;
    }
    chmod(&entry, mode & 0o700).err().map(|error| {
        format!(
            "could not restrict {} to its owner (mode {:o} kept): {error}",
            path.display(),
            mode & 0o777
        )
    })
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests;

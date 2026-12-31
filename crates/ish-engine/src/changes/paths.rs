//! Paths as the journal stores them, and what their names say.

use super::reasons::Why;
use ish_data_plane::events::RecordReason;
use std::path::{Component, Path, PathBuf};

/// The stored form of an absolute path: its bytes on Unix; elsewhere its text with `/` between
/// the parts. `None` when that form would not name the same file again.
pub(crate) fn stored(path: &Path) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(path.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        path.to_str()
            .map(|text| text.replace('\\', "/").into_bytes())
    }
}

pub(crate) fn from_stored(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).replace('/', "\\"))
    }
}

/// The stored path of `name`, as git prints it, below `top`.
pub(crate) fn below(top: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(top.len() + name.len() + 1);
    path.extend_from_slice(top);
    if !path.ends_with(b"/") {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// Whether `path` is the store file `store`, one SQLite keeps beside it, or lies in a folder ish
/// has beside it: all are named as the file with something after it.
pub(crate) fn of_store(path: &[u8], store: &[u8]) -> bool {
    !store.is_empty()
        && path.strip_prefix(store).is_some_and(|rest| {
            let beside = |end: &&str| relative(rest, end.as_bytes()).is_some();
            matches!(rest, b"" | b"-wal" | b"-shm" | b"-journal")
                || [".open", ".mcp", ".copies"].iter().any(beside)
        })
}

/// The part of the stored `path` below the stored `folder` (empty: the folder itself).
pub(crate) fn relative<'a>(path: &'a [u8], folder: &[u8]) -> Option<&'a [u8]> {
    let rest = path.strip_prefix(folder)?;
    if rest.is_empty() || folder.ends_with(b"/") {
        return Some(rest);
    }
    rest.strip_prefix(b"/")
}

/// The most specific of the stored `folders` that holds `path`.
pub(crate) fn folder_of<'f>(path: &[u8], folders: &'f [Vec<u8>]) -> Option<&'f Vec<u8>> {
    folders
        .iter()
        .filter(|folder| relative(path, folder).is_some_and(|rest| !rest.is_empty()))
        .max_by_key(|folder| folder.len())
}

/// Whether the path leads into git's own files.
pub(crate) fn in_git_folder(path: &[u8]) -> bool {
    path.split(|byte| *byte == b'/')
        .any(|part| part.eq_ignore_ascii_case(b".git"))
}

/// Why a file with such a name has no copy.
pub(crate) const CREDENTIALS: Why = Why::known(
    RecordReason::Secret,
    "its name says that it holds credentials, which are never copied",
);

/// Whether the file's name says that it holds credentials: it is never copied nor shown.
pub(crate) fn holds_credentials(path: &[u8]) -> bool {
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    if name.starts_with(".env") || name.ends_with(".env") {
        let kind = name.rsplit('.').next().unwrap_or("");
        return !matches!(
            kind,
            "example" | "sample" | "template" | "dist" | "defaults"
        );
    }
    if name.starts_with("id_") && !name.ends_with(".pub") {
        // the private half of an SSH key, under a name of its own or that of its kind
        const KINDS: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "id_xmss"];
        let of_a_kind = KINDS.iter().any(|kind| {
            name.strip_prefix(kind)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '_', '-']))
        });
        return of_a_kind || !name.contains('.');
    }
    const NAMES: &[&str] = &[
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        ".git-credentials",
        ".htpasswd",
        ".dockercfg",
        "credentials",
        "credentials.json",
        "credentials.toml",
        "service-account.json",
    ];
    const ENDINGS: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".kdbx",
        ".tfvars",
        ".ppk",
    ];
    NAMES.contains(&name.as_str()) || ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// Whether the name is one that ish gives a file while it replaces another.
pub(crate) fn is_temporary(path: &[u8]) -> bool {
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    name.starts_with(super::restore::TEMP_PREFIX.as_bytes())
        || (name.starts_with(b".") && name.ends_with(b".ish-tmp"))
}

/// The absolute path the file tools and git name the same way: the folder's links resolved, the
/// last part as it is (a link stays a link) but spelt as the file system spells it. Folders that
/// do not exist yet are kept by name.
pub(crate) fn settled(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut folder = path.to_path_buf();
    let Some(name) = path.file_name().map(ToOwned::to_owned) else {
        return path.to_path_buf();
    };
    if !folder.pop() {
        return path.to_path_buf();
    }
    let mut settled = loop {
        if let Ok(found) = ish_data_plane::paths::canonicalize(&folder) {
            break found;
        }
        match folder.file_name().map(ToOwned::to_owned) {
            Some(part) => {
                missing.push(part);
                folder.pop();
            }
            None => return path.to_path_buf(),
        }
    };
    let whole = missing.is_empty();
    for part in missing.into_iter().rev() {
        settled.push(part);
    }
    let named = settled.join(&name);
    if whole && std::fs::symlink_metadata(&named).is_ok_and(|found| found.is_file()) {
        // a file system that ignores case answers to any spelling
        if let Ok(real) = ish_data_plane::paths::canonicalize(&named) {
            if real.parent() == named.parent() {
                return real;
            }
        }
    }
    named
}

/// Whether a file stands at `path` under another spelling only: the file system ignores case and
/// the folder lists no such name.
pub(crate) fn only_another_spelling(path: &Path) -> bool {
    if std::fs::symlink_metadata(path).is_err() {
        return false;
    }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    // The same name in another case leads nowhere: this file system tells them apart.
    let swapped: String = name
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if std::fs::symlink_metadata(folder.join(swapped)).is_err() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    let listed = entries.flatten().any(|entry| entry.file_name() == name);
    !listed
}

/// Whether the folder is a real one, reached without a link: its own path names it.
pub(crate) fn unlinked(folder: &Path) -> bool {
    ish_data_plane::paths::canonicalize(folder).is_ok_and(|real| real == folder)
}

/// How a folder is reached by its path.
pub(crate) enum Reached {
    AsNamed,
    /// The file system spells it like this: in another case.
    Respelt(Vec<u8>),
    /// Through a link, or not at all.
    ThroughLink,
}

pub(crate) fn reached(folder: &Path) -> Reached {
    let real = ish_data_plane::paths::canonicalize(folder).ok();
    #[cfg(test)]
    let real = SPELLING
        .with_borrow(|spelling| spelling.get(folder).cloned())
        .or(real);
    let Some(real) = real else {
        return Reached::ThroughLink;
    };
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    match stored(&real) {
        _ if real == folder => Reached::AsNamed,
        Some(real_path) if lower(&real) == lower(folder) => Reached::Respelt(real_path),
        _ => Reached::ThroughLink,
    }
}

#[cfg(test)]
thread_local! {
    /// Folders the file system would answer to, with the names it has for them.
    pub(crate) static SPELLING: std::cell::RefCell<std::collections::HashMap<PathBuf, PathBuf>> =
        std::cell::RefCell::default();
}

/// Whether `path` holds only plain parts (no `.` or `..`).
pub(crate) fn plain(path: &Path) -> bool {
    path.components()
        .all(|part| !matches!(part, Component::CurDir | Component::ParentDir))
}

/// The absolute path as text for people and for JSON, as the system writes it.
pub(crate) fn shown(path: &[u8]) -> String {
    from_stored(path).display().to_string()
}

/// A path below a folder, as text with `/` between its parts on every system.
pub(crate) fn shown_below(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

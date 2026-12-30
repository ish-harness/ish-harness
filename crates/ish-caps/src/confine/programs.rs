//! Which command of a hook or an MCP server starts as it is named, and which from a private copy.
//!
//! Hooks and servers run unconfined. Where a confined command can replace a file such a command names, the file
//! is not started from there: what runs is a copy, in a folder of ish's own, of exactly the bytes the user trusted.
//!
//! Only the files a command *names* are looked at. What such a program loads by itself from the workspace (a
//! module beside a script, `make`'s rules, a folder given as an argument) is as open as the rest of it, and a
//! copied script does not find the files beside the original.

use super::{link_in, resolved, status, writable};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The largest file that is copied.
const MAX_PROGRAM_BYTES: u64 = 64 * 1024 * 1024;

/// How to start a hook's or an MCP server's command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramStart {
    /// With the words it was given: nothing it names can be changed by a confined command.
    AsNamed,
    /// With these words: each file of a writable folder is a private copy.
    Copied(Vec<String>),
    /// Not at all, and why.
    NotStarted(String),
}

/// Where the commands of a session run, for [`program_start`].
#[derive(Clone, Copy, Debug)]
pub struct ProgramPlace<'a> {
    /// The folder a relative word is looked up in.
    pub base: &'a Path,
    /// The folders confined commands write in.
    pub folders: &'a [PathBuf],
    /// The files the user trusted, resolved, each with the SHA-256 of its bytes in hex: those of a trusted
    /// project. `None` for a command of the user's own settings.
    pub trusted: Option<&'a BTreeMap<PathBuf, String>>,
    /// The folder of ish's own that copies are put in; not one of `folders` or in one.
    pub copies: &'a Path,
}

/// Decides how `words` (the program first) are started while the session's commands are confined, and makes the
/// copies. Call it at every start, with the files of [`ProgramStart::AsNamed`] also in
/// [`ConfinementSettings::protect`](super::ConfinementSettings::protect). Without confinement in force
/// ([`status`] claims nothing) every command starts as named.
pub fn program_start(words: &[String], place: &ProgramPlace<'_>) -> Result<ProgramStart, String> {
    if !status().files {
        return Ok(ProgramStart::AsNamed);
    }
    let keeps = cfg!(target_os = "macos") || super::probe::machine().mounts;
    decide(words, place, keeps)
}

/// `keeps`: a file in a writable folder can be kept as it is.
pub(super) fn decide(
    words: &[String],
    place: &ProgramPlace<'_>,
    keeps: bool,
) -> Result<ProgramStart, String> {
    let names: Vec<String> = place
        .folders
        .iter()
        .map(|folder| folder.to_string_lossy().into_owned())
        .collect();
    let folders = writable(&names)?;
    let mut started = words.to_vec();
    for (n, word) in words.iter().enumerate() {
        // A plain name is a program on `PATH`.
        let on_path = n == 0 && !word.contains(['/', '\\']);
        // The word, or what follows `=` in `--config=file`.
        let value = word.split_once('=').map(|(_, value)| value);
        for name in [Some(word.as_str()), value].into_iter().flatten() {
            if on_path || name.is_empty() || name.contains('\0') {
                continue;
            }
            let path = place.base.join(name);
            let Ok(real) = ish_data_plane::paths::canonicalize(&path) else {
                continue; // no file: a plain argument
            };
            if !real.is_file() {
                continue;
            }
            let link = link_in(&path, &folders);
            let inside = folders.iter().any(|folder| real.starts_with(folder));
            if link.is_none() && (!inside || keeps) {
                continue;
            }
            let not_started = |why: &str| {
                Ok(ProgramStart::NotStarted(format!(
                    "'{name}' lies in a workspace folder, where a confined command can change it, {why}"
                )))
            };
            let Some(trusted) = place.trusted else {
                return not_started("and this system cannot prevent that");
            };
            let Some(hash) = trusted.get(&real) else {
                return not_started("and it is not among the files that were trusted");
            };
            let bytes = match read(&real) {
                Ok(bytes) => bytes,
                Err(why) => return not_started(&format!("and it cannot be copied: {why}")),
            };
            if !hex(&bytes).eq_ignore_ascii_case(hash) {
                return not_started("and it is not what was trusted any more");
            }
            let copy = copy(&bytes, &real, place.copies, &folders)?;
            let copy = copy
                .to_str()
                .ok_or("the folder for private copies has a name that is not text")?;
            // `name` is the word or its end.
            started[n] = format!("{}{copy}", &word[..word.len() - name.len()]);
            break;
        }
    }
    Ok(if started == words {
        ProgramStart::AsNamed
    } else {
        ProgramStart::Copied(started)
    })
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // A FIFO put in the file's place does not hold the reader.
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("it is not a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROGRAM_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_PROGRAM_BYTES {
        return Err("it is too large".into());
    }
    Ok(bytes)
}

/// Puts `bytes` at `<copies>/<their hash>/<the original's name>` and returns that path. A copy already there is
/// used when it holds the same bytes.
fn copy(
    bytes: &[u8],
    original: &Path,
    copies: &Path,
    folders: &[PathBuf],
) -> Result<PathBuf, String> {
    let failed = |e: std::io::Error| format!("could not make a private copy of a program: {e}");
    let place = resolved(&[copies.to_owned()]);
    let open = place
        .iter()
        .any(|copies| folders.iter().any(|folder| copies.starts_with(folder)));
    if place.is_empty() || open {
        return Err("private copies of programs cannot lie in a workspace folder".into());
    }
    let folder = copies.join(hex(bytes));
    crate::private::create_dir_all(&folder).map_err(failed)?;
    let folder = ish_data_plane::paths::canonicalize(&folder).map_err(failed)?;
    let file = folder.join(original.file_name().unwrap_or_default());
    if read(&file).is_ok_and(|there| there == bytes) {
        return Ok(file);
    }
    let new = folder.join(format!(".{}", uuid::Uuid::new_v4().simple()));
    let made = crate::private::write(&new, bytes)
        .and_then(|()| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o500))?;
            }
            ish_data_plane::paths::replace_file(&new, &file)
        })
        .map_err(failed);
    if made.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    made.map(|()| file)
}

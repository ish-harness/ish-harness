//! The output folders of a session's copy.
//!
//! The history of a copied session names files of its source: outputs of commands and MCP results.
//! The copy gets folders of its own with the same files, so that it can still read them when the
//! source is deleted.
//!
//! - A file is a hard link where the system can make one, else a copy. The bytes of a link are
//!   shared: masking a file ([`crate::output_mask`]) masks it for both. The log of a job that still
//!   runs is linked too and grows in both; once it is rotated the copy keeps the older part.
//! - The marks of masked files and the positions of rotated logs are copied, never linked: each
//!   folder changes its own. Lock files and the notes of a masking under way stay behind; a note
//!   that a dead process left is worked off first.
//! - Links in the folders are not followed and not taken along.
//!
//! A folder that a caller chose for the outputs is not a session's: both go on using it.

use crate::mcp::model_output::{session_output_id, SESSION_MARKER};
use crate::os_sandbox::{output_base, real_folder, session_folder_name};
use crate::output_mask::{mask_folder, Reach, MARKS};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// The folders made for the copy of a session. They are removed again when this is dropped before
/// [`Self::keep`].
#[derive(Debug, Default)]
pub struct ForkedOutputs {
    made: Vec<PathBuf>,
    /// Folder name of the source → that of the copy.
    names: Vec<(String, String)>,
}

impl ForkedOutputs {
    /// Give session `new_id` what the output folders of session `id` hold.
    pub fn of_session(id: &str, new_id: &str) -> io::Result<Self> {
        match output_base()? {
            Some(base) => Self::in_base(&base, id, new_id, &|from, to| fs::hard_link(from, to)),
            None => Ok(Self::default()),
        }
    }

    fn in_base(base: &Path, id: &str, new_id: &str, link: Link<'_>) -> io::Result<Self> {
        let mut forked = Self::default();
        let mcp = (session_output_id(id), session_output_id(new_id));
        for (from, to, marker) in [(id, new_id, None), (&mcp.0, &mcp.1, Some(SESSION_MARKER))] {
            let (from, to) = (session_folder_name(from), session_folder_name(to));
            let (source, target) = (base.join(&from), base.join(&to));
            if real_folder(&source)?.is_none() {
                continue;
            }
            if fs::symlink_metadata(&target).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is there already", target.display()),
                ));
            }
            forked.made.push(target.clone());
            forked.names.push((from, to));
            crate::private::create_dir_all(&target)?;
            finish_masking(&source);
            // Before the files: what a mark says is masked was masked when its file is linked.
            if fs::symlink_metadata(source.join(MARKS)).is_ok_and(|meta| meta.is_file()) {
                copy(&source.join(MARKS), &target.join(MARKS))?;
            }
            // By this file the results of a session are found when they are old.
            if let Some(marker) = marker {
                crate::private::create_file(&target.join(marker))?;
            }
            take_along(&source, &target, link)?;
        }
        Ok(forked)
    }

    /// Whether the source had no output folder.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// `text`, plain or JSON, with the copy's folder in every path that names the source's.
    pub fn rename(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (from, to) in &self.names {
            text = rename_folder(&text, from, to);
        }
        text
    }

    /// The copy is stored: its folders stay.
    pub fn keep(mut self) {
        self.made.clear();
    }
}

impl Drop for ForkedOutputs {
    fn drop(&mut self) {
        for folder in &self.made {
            let _ = fs::remove_dir_all(folder);
        }
    }
}

type Link<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// `text` with `to` for the folder name `from` where it stands as a whole part of a path.
fn rename_folder(text: &str, from: &str, to: &str) -> String {
    let in_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '%' | '~');
    let mut renamed = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let (before, found) = rest.split_at(at);
        let after = &found[from.len()..];
        renamed.push_str(before);
        let whole = before.ends_with(['/', '\\']) && !after.starts_with(in_name);
        renamed.push_str(if whole { to } else { from });
        rest = after;
    }
    renamed.push_str(rest);
    renamed
}

/// Half a masked secret is not found again once its note is gone with the source: do now what a
/// dead process left to do.
fn finish_masking(folder: &Path) {
    let noted = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".mask"));
    if noted {
        mask_folder(folder, &Default::default(), Reach::Forms);
    }
}

/// Link or copy the files of the real folder `from` into the folder `to`.
fn take_along(from: &Path, to: &Path, link: Link<'_>) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        // what ish keeps for itself in the folder: locks, notes, marks
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if kind.is_dir() {
            crate::private::create_dir_all(&target)?;
            take_along(&source, &target, link)?;
        } else if kind.is_file() {
            let positions = source.extension() == Some(OsStr::new("pos"));
            let taken = if positions || link(&source, &target).is_err() {
                copy(&source, &target)
            } else {
                Ok(())
            };
            match taken {
                // removed or renamed since the folder was listed
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
    }
    Ok(())
}

/// Copy the file `from`, which is no link, to the owner's own file `to`, not while it is masked.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = open(from)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a file", from.display()),
        ));
    }
    let mut target = crate::private::create_file(to)?;
    io::copy(&mut source, &mut target)?;
    // The oldest MCP results go first when there are too many.
    if let Ok(changed) = meta.modified() {
        let _ = target.set_modified(changed);
    }
    Ok(())
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: a link is opened itself
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    // Shared with whoever writes the file; a masking of it is waited for.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for as long as `file` lives.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
    }
    Ok(file)
}

#[cfg(test)]
#[path = "output_fork_tests.rs"]
mod tests;

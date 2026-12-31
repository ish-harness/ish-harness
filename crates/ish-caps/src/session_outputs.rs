//! Where a session keeps the files its history names: the full outputs of its commands and tools, and,
//! in another folder, its cut MCP results.
//!
//! A stored session has them beside the file of its store, where nothing cleans but the delete of the
//! session. A session of a store in memory ends with its process: its folders are in the temporary folder.

use crate::os_sandbox::LocalSandbox;
use crate::output_mask::{mask_folder, Reach, Trust};
use ish_data_plane::redact::Redactor;
use std::io;
use std::path::{Path, PathBuf};

/// A folder of one session. Nothing is made until something is stored in it.
#[derive(Debug, Clone)]
pub struct SessionOutputs(Place);

#[derive(Debug, Clone)]
enum Place {
    /// In the temporary folder, by the name [`LocalSandbox`] knows it under.
    Temporary(String),
    /// `<root>/<id>`.
    Kept { root: PathBuf, id: String },
}

/// A session id that can be a file name as it is (the ids the host makes are).
pub fn plain(id: &str) -> bool {
    let fits = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
    !id.is_empty() && id.len() <= 64 && id.bytes().all(fits)
}

impl SessionOutputs {
    /// The folder of session `id` in `root`; in the temporary folder without one, or when the id is no
    /// file name.
    pub fn new(root: Option<PathBuf>, id: &str) -> Self {
        Self::named(root, id, || id.to_string())
    }

    /// [`Self::new`] of the session's MCP results, which are apart from the others.
    pub(crate) fn of_results(root: Option<PathBuf>, id: &str) -> Self {
        Self::named(root, id, || crate::mcp::model_output::session_output_id(id))
    }

    fn named(root: Option<PathBuf>, id: &str, temporary: impl FnOnce() -> String) -> Self {
        Self(match root.filter(|_| plain(id)) {
            Some(root) => Place::Kept {
                root,
                id: id.to_string(),
            },
            None => Place::Temporary(temporary()),
        })
    }

    /// The session's id.
    pub(crate) fn session_id(&self) -> Option<&str> {
        match &self.0 {
            Place::Temporary(name) => name.rsplit('/').next(),
            Place::Kept { id, .. } => Some(id),
        }
    }

    /// `sandbox`, storing full outputs in this folder.
    pub fn sandbox(&self, sandbox: LocalSandbox) -> LocalSandbox {
        match &self.0 {
            Place::Temporary(name) => sandbox.with_session_output_dir(name),
            Place::Kept { root, id } => sandbox.with_output_dir(root.join(id)),
        }
    }

    /// Mask what is in the folder and nobody writes, now that the secrets of the session's agent are known.
    pub fn mask(&self, masker: &Redactor) {
        match &self.0 {
            Place::Temporary(name) => LocalSandbox::mask_session_output_dir(name, masker),
            Place::Kept { root, id } => {
                mask_folder(&root.join(id), masker, Reach::Session, Trust::Process)
            }
        }
    }

    /// Remove the folder of a deleted session; whether there was one. After `Ok` it is gone, whatever was
    /// at work in it, and nothing in this process makes it again. A link is not followed.
    pub fn remove(&self) -> io::Result<bool> {
        let (root, id) = match &self.0 {
            Place::Temporary(name) => return LocalSandbox::remove_session_output_dir(name),
            Place::Kept { root, id } => (root, id),
        };
        let folder = root.join(id);
        crate::output_gone::retire(&folder);
        let left = crate::output_gone::remove_aside(&folder)?;
        if crate::os_sandbox::real_folder(&folder)?.is_none() {
            return Ok(left);
        }
        crate::output_gone::remove(&folder).map(|()| true)
    }

    /// How many bytes the files in the folder have, but for the note of what is masked in them.
    pub fn bytes(&self) -> u64 {
        let folder = match &self.0 {
            Place::Temporary(name) => crate::os_sandbox::session_output_root(name),
            Place::Kept { root, id } => root.join(id),
        };
        let mut folders = vec![folder];
        let mut bytes = 0;
        while let Some(folder) = folders.pop() {
            let real = crate::os_sandbox::real_folder(&folder).is_ok_and(|found| found.is_some());
            let entries = real.then(|| std::fs::read_dir(&folder).ok()).flatten();
            for entry in entries.into_iter().flatten().flatten() {
                if entry.file_name() == crate::output_mask::MARKS {
                    continue;
                }
                match entry.metadata() {
                    Ok(found) if found.is_dir() => folders.push(entry.path()),
                    Ok(found) if found.is_file() => bytes += found.len(),
                    _ => {}
                }
            }
        }
        bytes
    }

    /// The folder all sessions of a store have theirs in, unless it is the temporary one.
    pub(crate) fn root(&self) -> Option<&Path> {
        match &self.0 {
            Place::Temporary(_) => None,
            Place::Kept { root, .. } => Some(root),
        }
    }
}

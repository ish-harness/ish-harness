//! MCP tool results as a model gets them. Text over the output cap is cut the way the sandbox
//! tools cut theirs (the first 4,000 and the last 8,000 characters around an omission marker,
//! [`crate::output_cap`]) and the whole text is kept in a private folder of the client, which a
//! reader tool of the run pages through. A host that calls a tool itself
//! ([`NativeMcpClient::call_tool_output`]) gets the whole result.

use super::transports::NativeMcpClient;
use super::{tool_parts_text, ClientToolOutput};
use crate::file_tools::ToolOutputRecord;
use crate::os_sandbox::LocalSandbox;
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::types::MessagePart;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The name a run offers the reader of stored MCP results under, unless another tool has it.
pub const MCP_OUTPUT_READER: &str = "read_mcp_output";

/// What the reader of stored MCP results tells a model about itself.
pub const MCP_OUTPUT_READER_DESCRIPTION: &str = "Read the full text of an MCP tool result that was cut (the path its omission marker names) with line numbers from 1. Returns up to 2,000 lines or 51,200 bytes; when there is more it ends with `continue with offset=N` (or `offset=N byte_offset=B`).";

/// Most bytes of cut results the store of a client without a session keeps; the oldest are
/// removed to make room. A session's results stay until the session is deleted.
pub const MCP_STORED_OUTPUT_LIMIT_BYTES: u64 = 256 * 1024 * 1024;

/// The free space of the disk under which no more results are stored.
const MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// The free space of the disk that holds `path`, or `None` when the system does not say.
#[cfg(unix)]
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends in a NUL and `stat` is written whole when the call returns 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    // the types of both differ by system
    #[allow(clippy::unnecessary_cast)]
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            folder: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0_u64;
    // SAFETY: `path` ends in a NUL, `free` is a valid place for the answer, the others may be null.
    let done = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (done != 0).then_some(free)
}

#[cfg(not(any(unix, windows)))]
fn free_bytes(_path: &Path) -> Option<u64> {
    None
}

/// The file in a folder of stored results whose lock its owner holds while it lives.
const OWNER_MARKER: &str = ".mcp-owner";

/// Removes the folders of stored MCP results under `root` whose client is gone (its process died
/// before it could). A session's folder has no owner marker: it stays until the session is deleted.
fn remove_abandoned(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let marker = std::fs::OpenOptions::new()
            .write(true)
            .open(entry.path().join(OWNER_MARKER));
        let Ok(marker) = marker else {
            continue;
        };
        if marker.try_lock().is_ok() {
            // closed first: Windows does not remove a folder with an open file
            drop(marker);
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The name, for [`LocalSandbox`], of the folder of session `id`'s MCP results: its own, apart
/// from the folder of the session's sandbox outputs.
pub(crate) fn session_output_id(id: &str) -> String {
    format!("mcp/{id}")
}

/// Where the whole text of cut results is kept: a private folder, made by the first result that
/// is cut. A session's ([`McpOutputStore::for_session`]) stays until the session is deleted;
/// any other is removed with the store. A client has one of its own; clients that are given the
/// same one ([`NativeMcpClient::share_output_store`]) read each other's results, and a result
/// stays readable after the client that stored it is gone.
pub struct McpOutputStore {
    /// The locked marker of the folder: says that its owner is alive. A session's folder has
    /// none. Declared before the sandbox, so that it is closed before the folder is removed.
    owner: Mutex<Option<std::fs::File>>,
    /// Set once the folders beside this one were looked at.
    swept: std::sync::atomic::AtomicBool,
    sandbox: LocalSandbox,
    /// The stored files, oldest first, each with its size; `None` until the folder, which a
    /// session's earlier run may have filled, was looked at.
    files: Mutex<Option<VecDeque<(PathBuf, u64)>>>,
    /// The most bytes kept; `None` in a session's, where nothing is removed to make room.
    limit: Option<u64>,
    min_free: u64,
    session: Option<SessionFolder>,
}

/// Where a session's results are.
enum SessionFolder {
    /// In the temporary folder, by the name [`LocalSandbox`] knows it under.
    Temporary(String),
    /// A folder of a private folder that stays.
    Kept { root: PathBuf, folder: PathBuf },
}

impl Default for McpOutputStore {
    fn default() -> Self {
        Self::with_limit(MCP_STORED_OUTPUT_LIMIT_BYTES)
    }
}

impl McpOutputStore {
    /// A store that keeps at most `limit` bytes, the newest result always.
    pub fn with_limit(limit: u64) -> Self {
        Self {
            owner: Mutex::new(None),
            swept: Default::default(),
            sandbox: LocalSandbox::new(&std::env::temp_dir().to_string_lossy()),
            files: Mutex::new(None),
            limit: Some(limit),
            min_free: MIN_FREE_BYTES,
            session: None,
        }
    }

    /// The store of session `id` in the temporary folder, for one that is kept in memory only:
    /// the same folder for every store of that session, so that a stored path stays readable
    /// after the session is closed and loaded again.
    pub fn for_session(id: &str) -> Self {
        let name = session_output_id(id);
        let mut store = Self::default();
        store.sandbox = store.sandbox.with_session_output_dir(&name);
        store.limit = None;
        store.session = Some(SessionFolder::Temporary(name));
        store
    }

    /// The store of session `id` in the folder `<root>/<id>`, for a session that is stored:
    /// nothing but [`McpOutputStore::remove`] takes it away. `id` must be a plain file name.
    pub fn for_session_in(root: PathBuf, id: &str) -> Self {
        let folder = root.join(id);
        let mut store = Self::default();
        store.sandbox = store.sandbox.with_output_dir(&folder);
        store.limit = None;
        store.session = Some(SessionFolder::Kept { root, folder });
        store
    }

    /// Masks the results an earlier run of the session stored, now that the secrets of its agent are
    /// known ([`crate::output_mask`]).
    pub fn mask(&self, masker: &ish_data_plane::masking::SecretMasker) {
        match &self.session {
            None => {}
            Some(SessionFolder::Temporary(name)) => {
                LocalSandbox::mask_session_output_dir(name, masker);
            }
            Some(SessionFolder::Kept { folder, .. }) => {
                crate::output_mask::mask_folder(folder, masker, crate::output_mask::Reach::Session);
            }
        }
    }

    /// Removes a session's folder of results, for a deleted session.
    pub fn remove(&self) -> std::io::Result<bool> {
        match &self.session {
            None => Ok(false),
            Some(SessionFolder::Temporary(name)) => LocalSandbox::remove_session_output_dir(name),
            Some(SessionFolder::Kept { folder, .. }) => {
                crate::output_gone::retire(folder);
                let left = crate::output_gone::remove_aside(folder)?;
                // a link is not followed: neither the folder itself nor one inside it
                match std::fs::symlink_metadata(folder) {
                    Ok(found) if found.is_dir() => {
                        crate::output_gone::remove(folder).map(|()| true)
                    }
                    Ok(_) => Err(std::io::Error::other(format!(
                        "{} is not a folder; it is left alone",
                        folder.display()
                    ))),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(left),
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// The folder of results was removed, but its session stays: it may be made again.
    pub fn restore(&self) {
        match &self.session {
            None => {}
            Some(SessionFolder::Temporary(name)) => LocalSandbox::restore_session_output_dir(name),
            Some(SessionFolder::Kept { folder, .. }) => crate::output_gone::restore(folder),
        }
    }

    /// The session whose results these are.
    fn session_id(&self) -> Option<&str> {
        match self.session.as_ref()? {
            SessionFolder::Temporary(name) => name.rsplit('/').next(),
            SessionFolder::Kept { folder, .. } => folder.file_name()?.to_str(),
        }
    }

    /// The folder, once something made it.
    fn folder(&self) -> Option<PathBuf> {
        ish_data_plane::paths::canonicalize(&self.sandbox.output_dir).ok()
    }

    /// The results already in `folder`, oldest first.
    fn stored_in(folder: &Path) -> VecDeque<(PathBuf, u64)> {
        let mut found: Vec<_> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("mcp-"))
            .filter_map(|entry| {
                let meta = entry.metadata().ok()?;
                Some((meta.modified().ok()?, entry.path(), meta.len()))
            })
            .collect();
        found.sort();
        found
            .into_iter()
            .map(|(_, path, size)| (path, size))
            .collect()
    }

    /// Marks `folder` as this process's (not a session's, which outlives it), and removes, once,
    /// the folders of MCP results beside it whose owner is gone. Neither is needed to store a
    /// result, so a failure of either is left.
    fn claim(&self, folder: &Path) {
        match self.session {
            None if !self.mark(folder) => return,
            // nobody else's folder is beside it
            Some(SessionFolder::Kept { .. }) => return,
            _ => {}
        }
        if !self.swept.swap(true, std::sync::atomic::Ordering::Relaxed) {
            if let Some(root) = folder.parent() {
                remove_abandoned(root);
            }
        }
    }

    /// Whether `folder` holds this process's locked marker.
    fn mark(&self, folder: &Path) -> bool {
        let mut owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owner.is_some() {
            return true;
        }
        // locked before it has the name a sweep looks for
        let new = folder.join(format!("{OWNER_MARKER}.new"));
        let Ok(marker) = std::fs::File::create(&new) else {
            return false;
        };
        if marker.try_lock().is_err() || std::fs::rename(&new, folder.join(OWNER_MARKER)).is_err() {
            return false;
        }
        *owner = Some(marker);
        true
    }

    /// Stores nothing while the disk has less than `bytes` free (by default 1 GiB).
    pub fn with_min_free(mut self, bytes: u64) -> Self {
        self.min_free = bytes;
        self
    }

    /// Stores `bytes` as `name`, masked as the session's or, without one, the run's results are
    /// (`run`); `None` when the disk is nearly full.
    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        run: Option<Arc<SecretMasker>>,
    ) -> Result<Option<PathBuf>, String> {
        if let Some(SessionFolder::Kept { root, .. }) = &self.session {
            // on its own, so that it is as private as the folders in it
            crate::private::create_dir_all(root).map_err(|error| {
                format!("could not create the folder {}: {error}", root.display())
            })?;
        }
        let folder = self.sandbox.output_folder()?;
        self.claim(&folder);
        let needed = self.min_free.saturating_add(bytes.len() as u64);
        if free_bytes(&folder).is_some_and(|free| free < needed) {
            return Ok(None);
        }
        let path = folder.join(name);
        crate::private::write(&path, bytes)
            .map_err(|error| format!("could not store the MCP tool result: {error}"))?;
        let masker = crate::jobs::output_masker(self.session_id(), run);
        crate::output_mask::MaskUnlessDone::new(&path, masker.as_ref()).done();
        let Some(limit) = self.limit else {
            return Ok(Some(path));
        };
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let files = files.get_or_insert_with(|| {
            let mut files = Self::stored_in(&folder);
            files.retain(|(stored, _)| *stored != path);
            files
        });
        files.push_back((path.clone(), bytes.len() as u64));
        let mut total: u64 = files.iter().map(|(_, size)| size).sum();
        while total > limit && files.len() > 1 {
            if let Some((oldest, size)) = files.pop_front() {
                let _ = std::fs::remove_file(oldest);
                total -= size;
            }
        }
        Ok(Some(path))
    }
    /// `parts` of a result of `tool` as a model gets them ([`NativeMcpClient::cap_for_model`]), and
    /// where their whole text is when it was cut: a file whose name begins with `stem`.
    pub async fn cap(
        self: Arc<Self>,
        stem: &str,
        tool: &str,
        parts: Vec<MessagePart>,
        reader: &str,
    ) -> Result<(Vec<MessagePart>, Option<ToolOutputRecord>), String> {
        // the length of the text as the model gets it: the parts and the newlines joining them
        let texts = parts.iter().filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.chars().count() + 1),
            _ => None,
        });
        let text_chars = texts.sum::<usize>().saturating_sub(1);
        if text_chars <= crate::output_cap::OUTPUT_INLINE_LIMIT {
            return Ok((parts, None));
        }
        let text = parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let store = self;
        let path = format!("{stem}-{}.out", uuid::Uuid::new_v4().simple());
        let (tool, reader) = (tool.to_string(), reader.to_string());
        let run = crate::jobs::current_run_masker();
        let (view, stored) = tokio::task::spawn_blocking(move || {
            let path = store.write(&path, text.as_bytes(), run)?;
            let view = marked_view(&text, path.as_deref(), &reader);
            let record = path.map(|path| ToolOutputRecord {
                tool,
                raw_output_path: path,
                raw_bytes: text.len() as u64,
                truncated: true,
                omitted_chars: text.chars().count()
                    - crate::output_cap::OUTPUT_HEAD_CHARS
                    - crate::output_cap::OUTPUT_TAIL_CHARS,
                warnings: Vec::new(),
            });
            Ok::<_, String>((view, record))
        })
        .await
        .map_err(|error| format!("could not store the tool result: {error}"))??;
        let mut view = Some(MessagePart::text(view));
        let parts = parts
            .into_iter()
            .filter_map(|part| match part {
                MessagePart::Text { .. } => view.take(),
                other => Some(other),
            })
            .collect();
        Ok((parts, stored))
    }

    /// Whether a result is stored whose file name begins with `stem`.
    pub fn holds(&self, stem: &str) -> bool {
        let entries = self
            .folder()
            .and_then(|folder| std::fs::read_dir(folder).ok());
        let mut names = entries.into_iter().flatten().flatten();
        names.any(|entry| entry.file_name().to_string_lossy().starts_with(stem))
    }

    /// One page of a stored result: `arguments` are those of [`mcp_output_reader_schema`]. Only
    /// files of this store's folder can be read. `None`: there is no such file.
    pub async fn read(&self, reader: &str, arguments: Value) -> Option<Result<String, String>> {
        let path = arguments.get("path").and_then(Value::as_str)?;
        // a relative path names a file in the folder
        self.folder().filter(|folder| folder.join(path).exists())?;
        Some(self.sandbox.output_reader(reader).call(arguments).await)
    }
}

/// The arguments of the reader of stored MCP results.
pub fn mcp_output_reader_schema() -> Value {
    json!({"type": "object", "properties": {
        "path": {"type": "string"},
        "offset": {"type": "integer", "minimum": 1},
        "limit": {"type": "integer", "minimum": 1},
        "byte_offset": {"type": "integer", "minimum": 0}
    }, "required": ["path"]})
}

/// One `tools/call` result for a model.
#[derive(Clone, Debug)]
pub struct ModelToolOutput {
    /// The server flagged the result as a tool error (`isError`).
    pub is_error: bool,
    /// The content in order. Text of more than 12,000 characters in all is one part: its first
    /// 4,000 characters, the omission marker and its last 8,000.
    pub parts: Vec<MessagePart>,
    /// Where the whole text is when `parts` holds a cut view of it; `None` also when the disk was
    /// too full to store it, which the omission marker says.
    pub stored: Option<ToolOutputRecord>,
}

impl ModelToolOutput {
    /// The text form: see [`tool_parts_text`].
    pub fn text(&self) -> String {
        tool_parts_text(&self.parts)
    }
}

/// The first and last characters of `text` (over the cap) around a marker that names `full`
/// and `reader`, or says that the disk had no room for the whole text. The sandbox tools' marker also offers `grep` and `sed`; a run with MCP tools
/// need not have a shell, and only the reader is sure to reach the stored file.
fn marked_view(text: &str, full: Option<&Path>, reader: &str) -> String {
    use crate::output_cap::{OUTPUT_HEAD_CHARS, OUTPUT_TAIL_CHARS};
    let total = text.chars().count();
    let at = |count: usize| {
        text.char_indices()
            .nth(count)
            .map_or(text.len(), |(index, _)| index)
    };
    let rest = match full {
        Some(full) => format!(
            "full output: {} \u{2014} use {reader} with offset to see more",
            full.display()
        ),
        None => "the full output was not stored: the disk is nearly full".to_string(),
    };
    format!(
        "{}\n[\u{2026} {} characters omitted; {rest}]\n{}",
        &text[..at(OUTPUT_HEAD_CHARS)],
        total - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS,
        &text[at(total - OUTPUT_TAIL_CHARS)..]
    )
}

/// A file name part for `tool`: its letters, digits, `-` and `_`, at most 40 of them.
fn file_stem(tool: &str) -> String {
    let stem: String = tool
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(40)
        .collect();
    format!("mcp-{stem}")
}

impl NativeMcpClient {
    fn stored_outputs(&self) -> &Arc<McpOutputStore> {
        self.stored_outputs.get_or_init(Default::default)
    }

    /// Keeps this client's cut results in `store`; before the first one is stored.
    pub fn share_output_store(&self, store: Arc<McpOutputStore>) {
        let _ = self.stored_outputs.set(store);
    }

    /// The folder of this client's stored results, once a result was stored there.
    pub fn stored_output_folder(&self) -> Option<PathBuf> {
        self.stored_outputs.get()?.folder()
    }

    /// `tools/call` for a model: [`NativeMcpClient::call_tool_output`] through
    /// [`NativeMcpClient::cap_for_model`]. `reader` is the tool of the run that reads a stored
    /// result (the omission marker names it).
    pub async fn call_tool_for_model(
        &self,
        name: &str,
        arguments: &Value,
        reader: &str,
    ) -> Result<ModelToolOutput, String> {
        let output = self.call_tool_output(name, arguments).await?;
        self.cap_for_model(name, output, reader).await
    }

    /// `output` as a model gets it. Text parts of at most 12,000 characters together, the newlines
    /// that join them included, stay as they are. More is stored whole in this client's private folder and becomes one text part in
    /// the place of the first: the first 4,000 characters, a marker with the count left out, the
    /// path and `reader`, and the last 8,000. Images stay where they are (the image policy of the
    /// run applies to them when they are sent). The text is counted, cut and stored as the server
    /// sent it: a carriage return is a character like any other here (the sandbox's view of a
    /// shell's output, where one starts the line over, would drop text without a marker).
    pub async fn cap_for_model(
        &self,
        tool: &str,
        output: ClientToolOutput,
        reader: &str,
    ) -> Result<ModelToolOutput, String> {
        let ClientToolOutput { is_error, parts } = output;
        let (parts, stored) = self
            .stored_outputs()
            .clone()
            .cap(&file_stem(tool), tool, parts, reader)
            .await?;
        Ok(ModelToolOutput {
            is_error,
            parts,
            stored,
        })
    }

    /// One page of a stored result of this client: `arguments` are those of
    /// [`mcp_output_reader_schema`]. Only files of this client's folder can be read.
    pub async fn read_stored_output(&self, arguments: Value) -> Result<String, String> {
        let Some(path) = arguments.get("path").and_then(Value::as_str) else {
            return Err("path is required".to_string());
        };
        let missing = format!(
            "'{path}' is not a stored MCP tool result: it was removed (to make room, or \
             with its session), or another session stored it; call the tool again."
        );
        match self.stored_outputs.get() {
            Some(store) => store.read(MCP_OUTPUT_READER, arguments).await,
            None => None,
        }
        .unwrap_or(Err(missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_result_is_masked_where_it_is_kept() {
        let kept = tempfile::tempdir().unwrap();
        for stored in [false, true] {
            let id = format!("mask-{}", uuid::Uuid::new_v4());
            let masker = Arc::new(SecretMasker::new(vec!["correct-horse".into()]));
            crate::jobs::set_output_masker(&id, &masker);
            let store = match stored {
                false => McpOutputStore::for_session(&id),
                true => McpOutputStore::for_session_in(kept.path().join("sessions.db.mcp"), &id),
            }
            .with_min_free(0);
            let path = store
                .write("mcp-1.out", b"a correct-horse b", None)
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"a ************* b");
            // one that was kept before the secret was known
            std::fs::write(path.with_file_name("mcp-2.out"), "a battery-staple b").unwrap();
            store.mask(&SecretMasker::new(vec!["battery-staple".into()]));
            let masked = std::fs::read(path.with_file_name("mcp-2.out")).unwrap();
            assert_eq!(masked, b"a ************** b");
            assert!(store.remove().unwrap());
        }
    }

    /// Without a session, a result is masked as the run it belongs to masks it; not at all in a run
    /// that masks nothing.
    #[test]
    fn a_result_stored_without_a_session_is_masked_as_its_run_is() {
        let store = McpOutputStore::default().with_min_free(0);
        let masker = Arc::new(SecretMasker::new(vec!["correct-horse".into()]));
        for (name, run, kept) in [
            ("mcp-1.out", Some(masker), "a ************* b"),
            ("mcp-2.out", None, "a correct-horse b"),
        ] {
            let path = store.write(name, b"a correct-horse b", run).unwrap();
            assert_eq!(std::fs::read_to_string(path.unwrap()).unwrap(), kept);
        }
    }

    /// More than the limit of a client without a session: that store drops the oldest result, a
    /// session's keeps it.
    #[test]
    fn only_a_store_without_a_session_removes_results_to_make_room() {
        let id = format!("no-limit-{}", uuid::Uuid::new_v4());
        for (store, kept) in [
            (McpOutputStore::for_session(&id), true),
            (McpOutputStore::default(), false),
        ] {
            let folder = store.sandbox.output_folder().unwrap();
            let old = folder.join("mcp-old.out");
            // takes no space on the disk
            let file = std::fs::File::create(&old).unwrap();
            file.set_len(MCP_STORED_OUTPUT_LIMIT_BYTES).unwrap();
            let store = store.with_min_free(0);
            store.write("mcp-new.out", b"new", None).unwrap().unwrap();
            assert_eq!(old.exists(), kept);
            store.remove().unwrap();
        }
    }
}

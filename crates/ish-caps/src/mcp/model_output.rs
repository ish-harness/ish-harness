//! MCP tool results as a model gets them. Text over the output cap is cut the way the sandbox
//! tools cut theirs (the first 4,000 and the last 8,000 characters around an omission marker,
//! [`crate::output_cap`]) and the whole text is kept in a private folder of the client, which a
//! reader tool of the run pages through. A host that calls a tool itself
//! ([`NativeMcpClient::call_tool_output`]) gets the whole result.

use super::transports::NativeMcpClient;
use super::{tool_parts_text, ClientToolOutput};
use crate::file_tools::ToolOutputRecord;
use crate::os_sandbox::LocalSandbox;
use ish_data_plane::types::MessagePart;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The name a run offers the reader of stored MCP results under, unless another tool has it.
pub const MCP_OUTPUT_READER: &str = "read_mcp_output";

/// What the reader of stored MCP results tells a model about itself.
pub const MCP_OUTPUT_READER_DESCRIPTION: &str = "Read the full text of an MCP tool result that was cut (the path its omission marker names) with line numbers from 1. Returns up to 2,000 lines or 51,200 bytes; when there is more it ends with `continue with offset=N` (or `offset=N byte_offset=B`).";

/// Most bytes of cut results one store keeps; the oldest are removed to make room.
pub const MCP_STORED_OUTPUT_LIMIT_BYTES: u64 = 256 * 1024 * 1024;

/// The file in a folder of stored results whose lock its owner holds while it lives.
const OWNER_MARKER: &str = ".mcp-owner";

/// The marker of a session's folder of stored results, which is kept when its owner is gone.
const SESSION_MARKER: &str = ".mcp-session";

/// How long a session's stored results are kept after the last one was stored, while no process
/// holds them.
pub const MCP_STORED_OUTPUT_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Whether nothing in `folder` changed for [`MCP_STORED_OUTPUT_KEEP`].
fn is_old(folder: &Path) -> bool {
    let changed = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max();
    changed.is_some_and(|at| at.elapsed().is_ok_and(|age| age > MCP_STORED_OUTPUT_KEEP))
}

/// Removes the folders of stored MCP results under `root` that no process holds any more: a
/// client's (its process died before it could), and a session's once it is old.
fn remove_abandoned(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let open = |name: &str| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(entry.path().join(name))
        };
        let marker = match (open(OWNER_MARKER), open(SESSION_MARKER)) {
            (Ok(marker), _) => marker,
            (_, Ok(marker)) if is_old(&entry.path()) => marker,
            _ => continue,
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
fn session_output_id(id: &str) -> String {
    format!("mcp/{id}")
}

/// Where the whole text of cut results is kept: a private folder, made by the first result that
/// is cut. A session's ([`McpOutputStore::for_session`]) stays until the session is deleted or
/// is old; any other is removed with the store. A client has one of its own; clients that are given the
/// same one ([`NativeMcpClient::share_output_store`]) read each other's results, and a result
/// stays readable after the client that stored it is gone.
pub struct McpOutputStore {
    /// The locked marker of the folder: says that its owner is alive. Declared before the
    /// sandbox, so that it is closed before the folder is removed.
    owner: Mutex<Option<std::fs::File>>,
    sandbox: LocalSandbox,
    /// The stored files, oldest first, each with its size; `None` until the folder, which a
    /// session's earlier run may have filled, was looked at.
    files: Mutex<Option<VecDeque<(PathBuf, u64)>>>,
    limit: u64,
    session: Option<String>,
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
            sandbox: LocalSandbox::new(&std::env::temp_dir().to_string_lossy()),
            files: Mutex::new(None),
            limit,
            session: None,
        }
    }

    /// The store of session `id`: the same folder for every store of that session, so that a
    /// stored path stays readable after the session is closed and loaded again.
    pub fn for_session(id: &str) -> Self {
        let mut store = Self::default();
        store.sandbox = store
            .sandbox
            .with_session_output_dir(&session_output_id(id));
        store.session = Some(id.to_string());
        store
    }

    /// Removes a session's folder of results, for a deleted session.
    pub fn remove(&self) -> std::io::Result<bool> {
        let Some(id) = &self.session else {
            return Ok(false);
        };
        // closed first: Windows does not remove a folder with an open file
        self.owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        LocalSandbox::remove_session_output_dir(&session_output_id(id))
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

    /// Marks `folder` as this process's, once, and removes the folders of MCP results beside it
    /// whose owner is gone. Neither is needed to store a result, so a failure of either is left.
    fn claim(&self, folder: &Path) {
        let mut owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owner.is_some() {
            return;
        }
        let name = match self.session {
            Some(_) => SESSION_MARKER,
            None => OWNER_MARKER,
        };
        // locked before it has the name a sweep looks for
        let new = folder.join(format!("{name}.new"));
        let Ok(marker) = std::fs::File::create(&new) else {
            return;
        };
        if marker.try_lock().is_err() || std::fs::rename(&new, folder.join(name)).is_err() {
            return;
        }
        *owner = Some(marker);
        if let Some(root) = folder.parent() {
            remove_abandoned(root);
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let folder = self.sandbox.output_folder()?;
        self.claim(&folder);
        let path = folder.join(name);
        crate::private::write(&path, bytes)
            .map_err(|error| format!("could not store the MCP tool result: {error}"))?;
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
        while total > self.limit && files.len() > 1 {
            if let Some((oldest, size)) = files.pop_front() {
                let _ = std::fs::remove_file(oldest);
                total -= size;
            }
        }
        Ok(path)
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
    /// Where the whole text is when `parts` holds a cut view of it.
    pub stored: Option<ToolOutputRecord>,
}

impl ModelToolOutput {
    /// The text form: see [`tool_parts_text`].
    pub fn text(&self) -> String {
        tool_parts_text(&self.parts)
    }
}

/// The first and last characters of `text` (over the cap) around a marker that names `full`
/// and `reader`. The sandbox tools' marker also offers `grep` and `sed`; a run with MCP tools
/// need not have a shell, and only the reader is sure to reach the stored file.
fn marked_view(text: &str, full: &Path, reader: &str) -> String {
    use crate::output_cap::{OUTPUT_HEAD_CHARS, OUTPUT_TAIL_CHARS};
    let total = text.chars().count();
    let at = |count: usize| {
        text.char_indices()
            .nth(count)
            .map_or(text.len(), |(index, _)| index)
    };
    format!(
        "{}\n[\u{2026} {} characters omitted; full output: {} \u{2014} use {reader} with offset to see more]\n{}",
        &text[..at(OUTPUT_HEAD_CHARS)],
        total - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS,
        full.display(),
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
        // the length of the text as the model gets it: the parts and the newlines joining them
        let texts = parts.iter().filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.chars().count() + 1),
            _ => None,
        });
        let text_chars = texts.sum::<usize>().saturating_sub(1);
        if text_chars <= crate::output_cap::OUTPUT_INLINE_LIMIT {
            return Ok(ModelToolOutput {
                is_error,
                parts,
                stored: None,
            });
        }
        let text = parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let store = self.stored_outputs().clone();
        let path = format!("{}-{}.out", file_stem(tool), uuid::Uuid::new_v4().simple());
        let (tool, reader) = (tool.to_string(), reader.to_string());
        let (view, stored) = tokio::task::spawn_blocking(move || {
            let path = store.write(&path, text.as_bytes())?;
            let view = marked_view(&text, &path, &reader);
            let record = ToolOutputRecord {
                tool,
                raw_output_path: path,
                raw_bytes: text.len() as u64,
                truncated: true,
                omitted_chars: text.chars().count()
                    - crate::output_cap::OUTPUT_HEAD_CHARS
                    - crate::output_cap::OUTPUT_TAIL_CHARS,
                warnings: Vec::new(),
            };
            Ok::<_, String>((view, record))
        })
        .await
        .map_err(|error| format!("could not store the MCP tool result: {error}"))??;
        let stored = Some(stored);
        let mut view = Some(MessagePart::text(view));
        let parts = parts
            .into_iter()
            .filter_map(|part| match part {
                MessagePart::Text { .. } => view.take(),
                other => Some(other),
            })
            .collect();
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
        let stored = self.stored_outputs.get().filter(|store| {
            // a relative path names a file in the folder
            store
                .folder()
                .is_some_and(|folder| folder.join(path).exists())
        });
        let Some(store) = stored else {
            return Err(format!(
                "'{path}' is not a stored MCP tool result: it was removed (to make room, or \
                 because it was old), or another session stored it; call the tool again."
            ));
        };
        store
            .sandbox
            .output_reader(MCP_OUTPUT_READER)
            .call(arguments)
            .await
    }
}

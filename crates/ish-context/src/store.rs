use crate::document::DocumentIndex;
use crate::types::ChatMessage;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_KEY_PAYLOAD_BYTES: usize = 10 * 1024 * 1024; // 10MB ceiling
/// The most lines a grep returns on each side of a match.
pub const MAX_GREP_CONTEXT_LINES: usize = 100;
/// The most matches one grep returns.
pub const MAX_GREP_MATCHES: usize = 1_000;
/// The most bytes (of the lines as JSON, every copy counted) one [`ContextStore::grep`] returns.
pub const MAX_GREP_RESULT_BYTES: usize = 4 * 1024 * 1024;
/// The most bytes (of the lines as JSON) the grep of a tool call returns.
pub const MAX_GREP_TOOL_BYTES: usize = 64 * 1024;
/// What a match and a line add to a result besides the line's own text.
const GREP_MATCH_BYTES: usize = 128;
const GREP_LINE_BYTES: usize = 10;
/// The most keys a tool call may make the store hold.
pub const MAX_MODEL_KEYS: usize = 1_000;
/// The most bytes (keys, descriptions and values) tool calls may make the store hold.
pub const MAX_MODEL_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum ContextError {
    #[error("Key '{0}' not found in context store")]
    NotFound(String),
    #[error("Conflict on key '{key}'. Expected rev {expected}, but key was modified to rev {actual} by agent '{author}' at timestamp {timestamp:.2}. Tail preview:\n{tail_preview}")]
    Conflict {
        key: String,
        expected: u64,
        actual: u64,
        author: String,
        timestamp: f64,
        tail_preview: String,
    },
    #[error(
        "Payload for key '{key}' exceeds 10MB ceiling (size: {size} bytes, limit: {limit} bytes). Write less to this key: split the content over several keys."
    )]
    PayloadTooLarge {
        key: String,
        size: usize,
        limit: usize,
    },
    #[error("Invalid encoding: {0}")]
    InvalidEncoding(String),
    #[error("Line range {start}..={end} out of bounds for key '{key}' (total lines: {total})")]
    OutOfBounds {
        key: String,
        start: usize,
        end: usize,
        total: usize,
    },
    #[error("Invalid line range: start_line {start} is greater than end_line {end}")]
    InvalidRange { start: usize, end: usize },
    #[error("Regex error: {0}")]
    Regex(String),
    #[error("Section '{heading}' not found in key '{key}'")]
    SectionNotFound { key: String, heading: String },
    #[error("JSON path error on '{path}': {message}")]
    JsonPathError { path: String, message: String },
    #[error("Invalid JSON content: {0}")]
    InvalidJson(String),
    #[error("expected_rev must be a non-negative integer")]
    InvalidRevision,
    #[error("The context store is full: {0}. Delete a key or make one shorter first.")]
    StoreFull(String),
    #[error("The grep result of key '{key}' is over {limit} bytes and is not returned. Narrow the search: use a more specific pattern, fewer context_lines or a smaller max_matches. A line that is itself too long is read in parts by byte offset.")]
    GrepTooLarge { key: String, limit: usize },
}

fn expected_revision(args: &Value) -> Result<Option<u64>, ContextError> {
    match args.get("expected_rev") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or(ContextError::InvalidRevision),
    }
}

fn extract_tail_preview(value: &Value) -> String {
    let text = match value {
        Value::String(s) => s.as_str(),
        _ => return value.to_string(),
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        "(empty)".to_string()
    } else if lines.len() <= 3 {
        lines.join("\n")
    } else {
        lines[lines.len() - 3..].join("\n")
    }
}

/// The bytes `ch` takes in a JSON string.
fn json_bytes(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        ch if ch < ' ' => 6,
        ch => ch.len_utf8(),
    }
}

/// The part of `line` from a little before byte `at` that takes at most `max_bytes` of JSON.
fn clip_around(line: &str, at: usize, max_bytes: usize) -> String {
    let from = line.floor_char_boundary(at.saturating_sub(200));
    let mut used = 0;
    let part = line[from..].chars().take_while(|ch| {
        used += json_bytes(*ch);
        used <= max_bytes
    });
    let before = if from > 0 { "…" } else { "" };
    format!("{before}{}…[line cut]", part.collect::<String>())
}

fn grep_cut_note(key: &str) -> String {
    format!(
        "[Output cut at {MAX_GREP_TOOL_BYTES} bytes: there is more. Narrow the search with a more specific pattern, fewer context_lines or a smaller max_matches, or read lines of '{key}' with blackboard(action=\"read\", key=\"{key}\", start_line=..., end_line=...).]"
    )
}

fn validate_payload_size(key: &str, size: usize) -> Result<(), ContextError> {
    if size > MAX_KEY_PAYLOAD_BYTES {
        return Err(ContextError::PayloadTooLarge {
            key: key.to_string(),
            size,
            limit: MAX_KEY_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

fn default_revision() -> u64 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextEntry {
    pub key: String,
    pub value: Value,
    pub author: String,
    pub description: String,
    pub timestamp: f64,
    #[serde(default = "default_revision")]
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextSlice {
    pub key: String,
    pub total_bytes: usize,
    pub offset: usize,
    pub limit: usize,
    pub content: String,
    pub has_more: bool,
    #[serde(default = "default_revision")]
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextLineSlice {
    pub key: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub has_more: bool,
    #[serde(default = "default_revision")]
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrepMatch {
    pub line_number: usize,
    pub line_text: String,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
}

#[derive(Clone, Default)]
pub struct ContextStore {
    entries: Arc<RwLock<BTreeMap<String, ContextEntry>>>,
    /// Held while a tool call's write is measured and made.
    model_writes: Arc<Mutex<()>>,
    document_indexes: DocumentIndexCache,
    document_limits: crate::document::DocumentLimits,
}

impl ContextStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// A store whose document tools use `limits` instead of the Rust default output caps.
    pub fn with_document_limits(mut self, limits: crate::document::DocumentLimits) -> Self {
        self.document_limits = limits;
        self.document_indexes.write().clear();
        self
    }

    /// The output caps of this store's document tools.
    pub fn document_limits(&self) -> crate::document::DocumentLimits {
        self.document_limits
    }

    /// Canonical model-facing context tool contracts shared by the ABI and
    /// host adapters. Per-instance routing payloads are added by the ABI
    /// adapter; Python callbacks use the same descriptions and schemas.
    pub fn agent_tool_specs(include_artifact_tools: bool) -> Vec<Value> {
        let mut tools = vec![
            json!({"name":"blackboard","description":Self::blackboard_tool_description(),"parameters":Self::blackboard_tool_schema(),"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
            json!({"name":"write_context","description":"Write shared state to blackboard.","parameters":{"type":"object","properties":{"key":{"type":"string"},"value":{"type":"string"},"description":{"type":"string"},"expected_rev":{"type":"integer","minimum":0,"description":"Write only when the entry still has this revision."}},"required":["key","value"]},"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
            json!({"name":"read_context","description":"Read a shared context value.","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
            json!({"name":"list_context","description":"List shared context keys with previews.","parameters":{"type":"object","properties":{}},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
            json!({"name":"grep_context","description":"Search a context entry using a regular expression.","parameters":{"type":"object","properties":{"key":{"type":"string"},"pattern":{"type":"string"},"context_lines":{"type":"integer","minimum":0,"maximum":MAX_GREP_CONTEXT_LINES}},"required":["key","pattern"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
            json!({"name":"read_context_slice","description":"Read a line range from a context entry.","parameters":{"type":"object","properties":{"key":{"type":"string"},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}},"required":["key","start_line","end_line"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
        ];
        if include_artifact_tools {
            tools.extend([
                json!({"name":"write_artifact","description":"Write a file under the context storage root.","parameters":{"type":"object","properties":{"filename":{"type":"string"},"content":{"type":"string"}},"required":["filename","content"]},"read_only":false,"mutates":true,"parallel_safe":false}),
                json!({"name":"read_artifact","description":"Read a file under the context storage root.","parameters":{"type":"object","properties":{"filename":{"type":"string"}},"required":["filename"]},"read_only":true,"mutates":false,"parallel_safe":true}),
                json!({"name":"list_artifacts","description":"List files under the context storage root.","parameters":{"type":"object","properties":{}},"read_only":true,"mutates":false,"parallel_safe":true}),
            ]);
        }
        tools
    }

    /// Store `value` under `key` and return its revision. A value over
    /// [`MAX_KEY_PAYLOAD_BYTES`] is refused with [`ContextError::PayloadTooLarge`].
    pub fn set(
        &self,
        key: &str,
        value: Value,
        author: &str,
        description: &str,
        timestamp: Option<f64>,
    ) -> Result<u64, ContextError> {
        self.set_with_occ(key, value, author, description, timestamp, None)
    }

    pub fn set_with_occ(
        &self,
        key: &str,
        value: Value,
        author: &str,
        description: &str,
        timestamp: Option<f64>,
        expected_rev: Option<u64>,
    ) -> Result<u64, ContextError> {
        let timestamp = timestamp.unwrap_or_else(now_seconds);
        let size = match &value {
            Value::String(s) => s.len(),
            other => serde_json::to_string(other).map(|s| s.len()).unwrap_or(0),
        };
        validate_payload_size(key, size)?;

        let mut entries = self.entries.write();
        let revision = if let Some(existing) = entries.get(key) {
            if let Some(expected) = expected_rev {
                if existing.revision != expected {
                    return Err(ContextError::Conflict {
                        key: key.to_string(),
                        expected,
                        actual: existing.revision,
                        author: existing.author.clone(),
                        timestamp: existing.timestamp,
                        tail_preview: extract_tail_preview(&existing.value),
                    });
                }
            }
            existing.revision + 1
        } else {
            if let Some(expected) = expected_rev {
                if expected != 0 {
                    return Err(ContextError::Conflict {
                        key: key.to_string(),
                        expected,
                        actual: 0,
                        author: "none".to_string(),
                        timestamp: 0.0,
                        tail_preview: "(none)".to_string(),
                    });
                }
            }
            1
        };
        entries.insert(
            key.to_string(),
            ContextEntry {
                key: key.to_string(),
                value,
                author: author.to_string(),
                description: description.to_string(),
                timestamp,
                revision,
            },
        );
        Ok(revision)
    }

    /// Make a tool call's write of `added` bytes to `key` (beside what is there, or in its place),
    /// unless it would make the store hold more than a model may make it hold. A write that does
    /// not make the store larger is always made.
    fn model_write<T>(
        &self,
        key: &str,
        added: usize,
        beside: bool,
        write: impl FnOnce() -> Result<T, ContextError>,
    ) -> Result<T, ContextError> {
        let _writes = self.model_writes.lock();
        let (mut keys, mut total, mut held) = (0, 0usize, None);
        for (name, entry) in self.entries.read().iter() {
            let value = match &entry.value {
                Value::String(text) => text.len(),
                other => serde_json::to_string(other).map_or(0, |text| text.len()),
            };
            let size = name.len() + entry.description.len() + value;
            keys += 1;
            total = total.saturating_add(size);
            if name == key {
                held = Some(size);
            }
        }
        if held.is_none() && keys >= MAX_MODEL_KEYS {
            return Err(ContextError::StoreFull(format!(
                "a tool call may not add a key past {MAX_MODEL_KEYS}"
            )));
        }
        let old = held.unwrap_or(0);
        let new = key
            .len()
            .saturating_add(added)
            .saturating_add(if beside { old } else { 0 });
        let projected = (total - old).saturating_add(new);
        if added > 0 && projected > total && projected > MAX_MODEL_TOTAL_BYTES {
            return Err(ContextError::StoreFull(format!(
                "tool calls may not make it hold more than {MAX_MODEL_TOTAL_BYTES} bytes"
            )));
        }
        write()
    }

    /// Add `note` to the `evidence_notes` list, keeping the newest 40. The list is read and written
    /// under one lock, so notes added at the same time are all kept.
    fn add_evidence_note(&self, note: Value, author: &str) -> Result<(), ContextError> {
        const KEY: &str = "evidence_notes";
        let mut entries = self.entries.write();
        let existing = entries.get(KEY);
        let revision = existing.map_or(1, |entry| entry.revision + 1);
        let mut notes = match existing.map(|entry| &entry.value) {
            Some(Value::Array(notes)) => notes.clone(),
            Some(other) => vec![Value::String(other.to_string())],
            None => Vec::new(),
        };
        notes.push(note);
        if notes.len() > 40 {
            notes.drain(..notes.len() - 40);
        }
        let value = Value::Array(notes);
        validate_payload_size(KEY, value.to_string().len())?;
        entries.insert(
            KEY.to_string(),
            ContextEntry {
                key: KEY.to_string(),
                value,
                author: author.to_string(),
                description: "Evidence notes with source provenance".to_string(),
                timestamp: now_seconds(),
                revision,
            },
        );
        Ok(())
    }

    /// Append lines to the bottom of an existing entry.
    pub fn append(
        &self,
        key: &str,
        content: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> Result<u64, ContextError> {
        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        if let Some(exp) = expected_rev {
            if entry.revision != exp {
                return Err(ContextError::Conflict {
                    key: key.to_string(),
                    expected: exp,
                    actual: entry.revision,
                    author: entry.author.clone(),
                    timestamp: entry.timestamp,
                    tail_preview: extract_tail_preview(&entry.value),
                });
            }
        }

        let existing_text = match &entry.value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };

        let new_text = if existing_text.is_empty() {
            content.to_string()
        } else if existing_text.ends_with('\n') {
            format!("{existing_text}{content}")
        } else {
            format!("{existing_text}\n{content}")
        };

        validate_payload_size(key, new_text.len())?;

        entry.value = Value::String(new_text);
        entry.author = author.to_string();
        entry.revision += 1;
        entry.timestamp = now_seconds();
        Ok(entry.revision)
    }

    /// Surgically replace a 1-indexed line range with new content.
    pub fn replace_lines(
        &self,
        key: &str,
        start_line: usize,
        end_line: usize,
        replacement: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> Result<u64, ContextError> {
        if start_line == 0 || start_line > end_line {
            return Err(ContextError::InvalidRange {
                start: start_line,
                end: end_line,
            });
        }

        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        if let Some(exp) = expected_rev {
            if entry.revision != exp {
                return Err(ContextError::Conflict {
                    key: key.to_string(),
                    expected: exp,
                    actual: entry.revision,
                    author: entry.author.clone(),
                    timestamp: entry.timestamp,
                    tail_preview: extract_tail_preview(&entry.value),
                });
            }
        }

        let text = match &entry.value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let mut lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();

        if total_lines == 0 {
            validate_payload_size(key, replacement.len())?;
            entry.value = Value::String(replacement.to_string());
            entry.author = author.to_string();
            entry.revision += 1;
            entry.timestamp = now_seconds();
            return Ok(entry.revision);
        }

        if start_line > total_lines {
            return Err(ContextError::OutOfBounds {
                key: key.to_string(),
                start: start_line,
                end: end_line,
                total: total_lines,
            });
        }

        let clamped_end = end_line.min(total_lines);
        let replacement_lines: Vec<&str> = if replacement.is_empty() {
            Vec::new()
        } else {
            replacement.lines().collect()
        };

        lines.splice((start_line - 1)..clamped_end, replacement_lines);

        let new_text = lines.join("\n");
        validate_payload_size(key, new_text.len())?;

        entry.value = Value::String(new_text);
        entry.author = author.to_string();
        entry.revision += 1;
        entry.timestamp = now_seconds();
        Ok(entry.revision)
    }

    pub fn delete_with_occ(
        &self,
        key: &str,
        _author: &str,
        expected_rev: Option<u64>,
    ) -> Result<u64, ContextError> {
        let mut entries = self.entries.write();
        let existing = entries
            .get(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        if let Some(exp) = expected_rev {
            if existing.revision != exp {
                return Err(ContextError::Conflict {
                    key: key.to_string(),
                    expected: exp,
                    actual: existing.revision,
                    author: existing.author.clone(),
                    timestamp: existing.timestamp,
                    tail_preview: extract_tail_preview(&existing.value),
                });
            }
        }
        let rev = existing.revision;
        entries.remove(key);
        self.document_indexes.write().remove(key);
        Ok(rev)
    }

    pub fn get(&self, key: &str) -> Option<ContextEntry> {
        self.entries.read().get(key).cloned()
    }

    fn document_index(&self, key: &str) -> Result<Arc<DocumentIndex>, ContextError> {
        let entry = self
            .entries
            .read()
            .get(key)
            .cloned()
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;
        let source = match entry.value {
            Value::String(text) => text,
            value => serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        };
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        let source_hash = hasher.finish();
        if let Some((revision, cached_hash, index)) = self.document_indexes.read().get(key) {
            if *revision == entry.revision && *cached_hash == source_hash {
                return Ok(index.clone());
            }
        }
        let index = Arc::new(DocumentIndex::with_limits(
            &source,
            None,
            self.document_limits,
        ));
        self.document_indexes.write().insert(
            key.to_string(),
            (entry.revision, source_hash, index.clone()),
        );
        Ok(index)
    }

    /// Describe a stored value's detected format, structure, size, and preview.
    pub fn document_inspect(&self, key: &str) -> Result<String, ContextError> {
        Ok(self.document_index(key)?.inspect())
    }

    /// Search a stored value with modality-aware ranking and source locations.
    pub fn document_search(
        &self,
        key: &str,
        query: &str,
        limit: usize,
    ) -> Result<String, ContextError> {
        Ok(self.document_index(key)?.search(query, limit))
    }

    /// Compare labeled queries over a shared document index.
    pub fn document_compare(
        &self,
        key: &str,
        queries: &[(String, String)],
        limit_each: usize,
    ) -> Result<String, ContextError> {
        Ok(self.document_index(key)?.compare(queries, limit_each))
    }

    /// Read a bounded range, a structured path, or an explicitly requested full value.
    pub fn document_read(
        &self,
        key: &str,
        start_line: usize,
        end_line: Option<usize>,
        path: Option<&str>,
        full: bool,
    ) -> Result<String, ContextError> {
        self.document_index(key)?
            .read(start_line, end_line, path, full)
    }

    /// Return retrieval counters for this indexed entry.
    pub fn document_stats(&self, key: &str) -> Result<String, ContextError> {
        Ok(self.document_index(key)?.stats_json())
    }

    pub fn has(&self, key: &str) -> bool {
        self.entries.read().contains_key(key)
    }

    pub fn delete(&self, key: &str) -> bool {
        let removed = self.entries.write().remove(key).is_some();
        if removed {
            self.document_indexes.write().remove(key);
        }
        removed
    }

    pub fn list(&self) -> Vec<ContextEntry> {
        self.entries.read().values().cloned().collect()
    }

    pub fn clear(&self) {
        self.entries.write().clear();
        self.document_indexes.write().clear();
    }

    /// Read a 1-indexed line range. If total_lines < 300, returns all lines automatically (Threshold Gating).
    pub fn read_line_range(
        &self,
        key: &str,
        start_line: usize,
        end_line: usize,
    ) -> Option<ContextLineSlice> {
        let entry = self.entries.read().get(key)?.clone();
        let text = match &entry.value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        if start_line == 0 || (total_lines > 0 && start_line > total_lines) {
            return None;
        }
        if total_lines == 0 {
            return Some(ContextLineSlice {
                key: key.to_string(),
                total_lines: 0,
                start_line: 1,
                end_line: 0,
                content: String::new(),
                has_more: false,
                revision: entry.revision,
            });
        }
        // Golden Rule 1: Threshold Gating
        if total_lines < 300 {
            return Some(ContextLineSlice {
                key: key.to_string(),
                total_lines,
                start_line: 1,
                end_line: total_lines,
                content: text,
                has_more: false,
                revision: entry.revision,
            });
        }
        let end = end_line.min(total_lines);
        if start_line > end {
            return None;
        }
        let content = lines[start_line - 1..end].join("\n");
        Some(ContextLineSlice {
            key: key.to_string(),
            total_lines,
            start_line,
            end_line: end,
            content,
            has_more: end < total_lines,
            revision: entry.revision,
        })
    }

    /// Render a bounded, numbered text range with revision and continuation metadata.
    pub fn read_formatted_slice(
        &self,
        key: &str,
        start_line: usize,
        end_line: Option<usize>,
    ) -> Result<String, ContextError> {
        let entry = self
            .get(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;
        let text = match &entry.value {
            Value::String(value) => value.clone(),
            other => other.to_string(),
        };
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 {
            return Ok(format!(
                "[Blackboard Slice: key='{key}' | Lines 0-0 of 0 | rev {}]\n(Empty)\n[End of requested slice]",
                entry.revision
            ));
        }
        let start = start_line.max(1);
        if start > total {
            return Err(ContextError::OutOfBounds {
                key: key.to_string(),
                start,
                end: end_line.unwrap_or(total),
                total,
            });
        }
        let requested_end = end_line.unwrap_or(total).min(total);
        if start > requested_end {
            return Err(ContextError::InvalidRange {
                start,
                end: requested_end,
            });
        }
        const MAX_LINES: usize = 150;
        const MAX_BYTES: usize = 16_384;
        let mut accumulated = 0usize;
        let mut actual_end = start;
        let mut clamped_by_lines = false;
        let mut clamped_by_bytes = false;
        for line_no in start..=requested_end {
            if line_no - start >= MAX_LINES {
                clamped_by_lines = true;
                break;
            }
            let line = lines[line_no - 1];
            let line_bytes = line.len() + 1;
            if accumulated + line_bytes > MAX_BYTES && line_no > start {
                clamped_by_bytes = true;
                break;
            }
            accumulated += line_bytes;
            actual_end = line_no;
        }
        let width = actual_end.to_string().len();
        let mut output = vec![format!(
            "[Blackboard Slice: key='{key}' | Lines {start}-{actual_end} of {total} | rev {}]",
            entry.revision
        )];
        let mut single_line_clamped = false;
        for line_no in start..=actual_end {
            let line = lines[line_no - 1];
            if line.len() > MAX_BYTES && line_no == start {
                let safe_end = line.floor_char_boundary(MAX_BYTES);
                output.push(format!("{line_no:>width$} | {}", &line[..safe_end]));
                single_line_clamped = true;
            } else {
                output.push(format!("{line_no:>width$} | {line}"));
            }
        }
        if clamped_by_lines || clamped_by_bytes || actual_end < requested_end || single_line_clamped
        {
            output.push(format!(
                "[Output clamped at {MAX_LINES} lines / 16KB. To read next, call: blackboard(action=\"read\", key=\"{key}\", start_line={}, end_line={requested_end})]",
                actual_end + 1
            ));
        } else {
            output.push("[End of requested slice]".to_string());
        }
        Ok(output.join("\n"))
    }

    /// Search one text entry and render numbered matches with one line of context.
    pub fn search_formatted(
        &self,
        key: &str,
        query: &str,
        use_regex: bool,
        max_matches: usize,
    ) -> Result<String, ContextError> {
        let entry = self
            .get(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;
        let text = match &entry.value {
            Value::String(value) => value.as_str(),
            _ => return Ok(format!("Key '{key}' does not contain text.")),
        };
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            return Ok(format!("Key '{key}' is empty."));
        }
        let regex = if use_regex {
            Some(regex::Regex::new(query).map_err(|error| ContextError::Regex(error.to_string()))?)
        } else {
            None
        };
        let query_lower = query.to_lowercase();
        let mut matches = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            let matched = regex.as_ref().map_or_else(
                || line.to_lowercase().contains(&query_lower),
                |pattern| pattern.is_match(line),
            );
            if matched {
                let start = idx.saturating_sub(1);
                let end = (idx + 2).min(lines.len());
                let width = end.to_string().len();
                let mut block = vec![format!("Match at line {}:", idx + 1)];
                for (offset, content) in lines[start..end].iter().enumerate() {
                    let number = start + offset + 1;
                    block.push(format!("{number:>width$} | {content}"));
                }
                matches.push(block.join("\n"));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }
        if matches.is_empty() {
            Ok(format!("No matches found for '{query}' in '{key}'."))
        } else {
            Ok(matches.join("\n\n"))
        }
    }

    /// Render the stored entries as compact blackboard metadata and previews.
    pub fn list_formatted(&self) -> String {
        let entries = self.list();
        if entries.is_empty() {
            return "(Empty blackboard)".to_string();
        }
        entries
            .into_iter()
            .map(|entry| {
                let text = match &entry.value {
                    Value::String(value) => value.as_str(),
                    _ => "",
                };
                let preview = if text.len() > 80 {
                    let end = text.floor_char_boundary(80);
                    format!("{}...", &text[..end])
                } else {
                    text.to_string()
                };
                format!(
                    "- {}: {} lines ({} bytes) [rev {}] | Preview: {:?}",
                    entry.key,
                    text.lines().count(),
                    text.len(),
                    entry.revision,
                    preview
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Return the shared parameter schema for the progressive blackboard tool.
    pub fn blackboard_tool_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "inspect", "search", "compare", "grep", "read", "full_read", "section", "project", "remember", "evidence", "write", "append", "replace_lines", "patch", "delete"]},
                "key": {"type": "string", "description": "Target key in shared context."},
                "query": {"type": "string", "description": "Terms used for modality-aware retrieval."},
                "queries": {"type": "array", "maxItems": 8, "items": {"type": "object", "properties": {"label": {"type": "string", "maxLength": 80}, "query": {"type": "string", "maxLength": 2000}}, "required": ["label", "query"]}},
                "limit": {"type": "integer", "minimum": 1, "maximum": 12},
                "limit_each": {"type": "integer", "minimum": 1, "maximum": 3},
                "pattern": {"type": "string", "description": "Literal or regular-expression pattern for grep."},
                "context_lines": {"type": "integer", "minimum": 0, "maximum": MAX_GREP_CONTEXT_LINES},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": MAX_GREP_MATCHES},
                "start_line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1},
                "path": {"type": "string", "description": "JSON/YAML projection or patch path."},
                "heading": {"type": "string"},
                "max_depth": {"type": "integer", "minimum": 1},
                "index": {"type": "integer", "minimum": 1},
                "full": {"type": "boolean"},
                "content": {"type": "string", "description": "Value to write, append, replace, or patch."},
                "expected_rev": {"type": "integer", "minimum": 0},
                "note": {"type": "string", "maxLength": 1200, "description": "Evidence note with source location."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    /// Return the shared description shown to models for the progressive tool.
    pub const fn blackboard_tool_description() -> &'static str {
        "Progressively search, inspect, compare, read, project, and update shared blackboard data."
    }

    /// Execute one of the compact standard Context tools exposed to agents.
    pub fn context_tool_action(&self, tool: &str, args: &Value, agent_name: &str) -> String {
        let key = args.get("key").and_then(Value::as_str).unwrap_or("");
        match tool {
            "write_context" => {
                let Some(value) = args.get("value").and_then(Value::as_str) else {
                    return "Error: 'value' must be a string.".into();
                };
                let expected_rev = match expected_revision(args) {
                    Ok(revision) => revision,
                    Err(error) => return format!("Error: {error}"),
                };
                let description = args
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match self.model_write(key, description.len() + value.len(), false, || {
                    self.set_with_occ(
                        key,
                        Value::String(value.to_string()),
                        agent_name,
                        description,
                        None,
                        expected_rev,
                    )
                }) {
                    Ok(_) => format!("Successfully saved '{key}' to shared context."),
                    Err(error) => format!("Error: {error}"),
                }
            }
            "read_context" => match self.get(key) {
                None => format!("Key '{key}' not found."),
                Some(entry) => match entry.value {
                    Value::String(value) => value,
                    value @ (Value::Array(_) | Value::Object(_)) => {
                        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
                    }
                    value => value.to_string(),
                },
            },
            "list_context" => {
                let rows = self
                    .list()
                    .into_iter()
                    .map(|entry| {
                        let text = match entry.value {
                            Value::String(value) => value,
                            value => value.to_string(),
                        };
                        let preview = text.chars().take(120).collect::<String>();
                        let preview = if text.chars().count() > 120 {
                            format!("{preview}...")
                        } else {
                            preview
                        };
                        format!("- `{}`: {preview}", entry.key)
                    })
                    .collect::<Vec<_>>();
                if rows.is_empty() {
                    "Empty.".into()
                } else {
                    rows.join("\n")
                }
            }
            "grep_context" => {
                let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                // Only the matching lines are shown, so no context is collected.
                match self.scan_grep(key, pattern, 0, 20, MAX_GREP_TOOL_BYTES, true) {
                    Err(error) => format!("Error executing grep: {error}"),
                    Ok((matches, _)) if matches.is_empty() => {
                        format!("No matches found for pattern '{pattern}' in key '{key}'.")
                    }
                    Ok((matches, cut)) => {
                        let mut output = matches
                            .into_iter()
                            .map(|item| format!("L{}: {}", item.line_number, item.line_text))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if cut {
                            output.push('\n');
                            output.push_str(&grep_cut_note(key));
                        }
                        output
                    }
                }
            }
            "read_context_slice" => {
                let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1) as usize;
                let end = args
                    .get("end_line")
                    .and_then(Value::as_u64)
                    .unwrap_or(start as u64) as usize;
                match self.read_line_range(key, start, end) {
                    None => format!("Key '{key}' not found or out of bounds."),
                    Some(slice) => format!(
                        "--- Lines {}-{} of {} ---\n{}",
                        slice.start_line, slice.end_line, slice.total_lines, slice.content
                    ),
                }
            }
            _ => format!("Error: Unknown context tool '{tool}'."),
        }
    }

    /// Execute the progressive blackboard action contract shared by all SDKs.
    pub fn blackboard_action(&self, args: &Value, agent_name: &str) -> String {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let key = args
            .get("key")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| args.get("default_key").and_then(Value::as_str))
            .unwrap_or("document")
            .trim();
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let content = args.get("content").and_then(Value::as_str);
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let expected_rev = if matches!(
            action.as_str(),
            "write" | "append" | "replace_lines" | "patch" | "delete"
        ) {
            match expected_revision(args) {
                Ok(revision) => revision,
                Err(error) => return format!("Error: {error}"),
            }
        } else {
            None
        };
        let result = (|| -> Result<String, ContextError> {
            match action.as_str() {
                "list" => Ok(self.list_formatted()),
                "inspect" => self.document_inspect(key),
                "search" => {
                    if query.trim().is_empty() {
                        if let Some(queries) = args.get("queries").and_then(Value::as_array) {
                            if !queries.is_empty() {
                                let normalized = json!({
                                    "action": "compare",
                                    "key": key,
                                    "queries": queries,
                                    "limit_each": args.get("limit_each").cloned().unwrap_or(Value::from(1))
                                });
                                return Ok(self.blackboard_action(&normalized, agent_name));
                            }
                        }
                        return Ok("Provide a search query, or pass labeled queries for batch comparison.".into());
                    }
                    self.document_search(key, query, args.get("limit").and_then(Value::as_u64).unwrap_or(6) as usize)
                }
                "compare" => {
                    let queries = args.get("queries").and_then(Value::as_array).into_iter().flatten().take(8)
                        .map(|item| (item.get("label").and_then(Value::as_str).filter(|label| !label.is_empty()).unwrap_or("query").to_string(), item.get("query").and_then(Value::as_str).unwrap_or("").to_string()))
                        .collect::<Vec<_>>();
                    if queries.is_empty() { return Ok("Provide labeled queries to compare.".into()); }
                    self.document_compare(key, &queries, args.get("limit_each").and_then(Value::as_u64).unwrap_or(1) as usize)
                }
                "grep" => {
                    let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                    if pattern.is_empty() { return Ok("Provide a grep pattern.".into()); }
                    let (matches, cut) = self.scan_grep(key, pattern, args.get("context_lines").and_then(Value::as_u64).unwrap_or(2) as usize, args.get("max_matches").and_then(Value::as_u64).unwrap_or(20) as usize, MAX_GREP_TOOL_BYTES, true)?;
                    if matches.is_empty() { return Ok("No matches found.".into()); }
                    let mut output = serde_json::to_string_pretty(&matches).map_err(|error| ContextError::InvalidEncoding(error.to_string()))?;
                    if cut { output.push('\n'); output.push_str(&grep_cut_note(key)); }
                    Ok(output)
                }
                "read" | "full_read" => self.document_read(key,
                    args.get("start_line").and_then(Value::as_u64).unwrap_or(1) as usize,
                    args.get("end_line").and_then(Value::as_u64).map(|v| v as usize),
                    args.get("path").and_then(Value::as_str),
                    action == "full_read" || args.get("full").and_then(Value::as_bool).unwrap_or(false)),
                "section" => {
                    let heading = args.get("heading").and_then(Value::as_str).unwrap_or("");
                    if heading.is_empty() { self.list_sections(key) }
                    else { self.read_section(key, heading, args.get("max_depth").and_then(Value::as_u64).map(|v| v as usize), args.get("index").and_then(Value::as_u64).map(|v| v as usize)) }
                }
                "project" => {
                    if path.is_empty() { return Ok("Provide a JSON/YAML path to project.".into()); }
                    self.project_json(key, path)
                }
                "write" => {
                    let Some(value) = content else { return Ok("Provide content for write action.".into()); };
                    let revision = self.model_write(key, value.len(), false, || self.set_with_occ(key, Value::String(value.to_string()), agent_name, "", None, expected_rev))?;
                    Ok(format!("Successfully wrote key '{key}' [rev {revision}]."))
                }
                "append" => {
                    let Some(value) = content else { return Ok("Provide content for append action.".into()); };
                    let revision = self.model_write(key, value.len().saturating_add(1), true, || self.append(key, value, agent_name, expected_rev))?;
                    Ok(format!("Successfully appended to key '{key}' [rev {revision}]."))
                }
                "replace_lines" => {
                    let (Some(start), Some(end)) = (args.get("start_line").and_then(Value::as_u64), args.get("end_line").and_then(Value::as_u64))
                        else { return Ok("Provide start_line and end_line for replace_lines.".into()); };
                    let text = content.unwrap_or("");
                    let revision = self.model_write(key, text.len(), true, || self.replace_lines(key, start as usize, end as usize, text, agent_name, expected_rev))?;
                    Ok(format!("Successfully replaced lines {start}-{end} in key '{key}' [rev {revision}]."))
                }
                "patch" => {
                    if path.is_empty() || content.is_none() { return Ok("Provide path and JSON content for patch action.".into()); }
                    let text = content.unwrap_or_default();
                    let revision = self.model_write(key, path.len().saturating_add(text.len()), true, || self.patch_json(key, path, text, agent_name, expected_rev))?;
                    Ok(format!("Successfully patched path '{path}' in key '{key}' [rev {revision}]."))
                }
                "delete" => {
                    let revision = self.delete_with_occ(key, agent_name, expected_rev)?;
                    Ok(format!("Successfully deleted key '{key}' [rev {revision}]."))
                }
                "remember" => {
                    let note = args.get("note").and_then(Value::as_str).unwrap_or("").trim();
                    if note.is_empty() { return Ok("Provide a concise evidence note with a source location.".into()); }
                    let record = json!({"note": note.chars().take(1200).collect::<String>(), "source_key": key});
                    self.model_write("evidence_notes", record.to_string().len(), true, || self.add_evidence_note(record, agent_name))?;
                    Ok("Saved evidence note; source remains available.".into())
                }
                "evidence" => {
                    let records = self.get("evidence_notes").map(|entry| entry.value).unwrap_or_else(|| Value::Array(Vec::new()));
                    if records.as_array().is_none_or(Vec::is_empty) { Ok("No evidence notes saved.".into()) }
                    else { serde_json::to_string_pretty(&records).map_err(|error| ContextError::InvalidEncoding(error.to_string())) }
                }
                _ => Ok("Valid actions: list, inspect, search, compare, grep, read, full_read, section, project, remember, evidence, write, append, replace_lines, patch, delete.".into()),
            }
        })();
        match result {
            Ok(output) => output,
            Err(error) => format!("Error: {error}"),
        }
    }

    /// Read a byte slice. Uses str::floor_char_boundary to guarantee valid UTF-8 boundaries.
    pub fn read_byte_slice(&self, key: &str, offset: usize, limit: usize) -> Option<ContextSlice> {
        let entry = self.entries.read().get(key)?.clone();
        let text = match &entry.value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let total_bytes = text.len();
        if offset > total_bytes || (total_bytes > 0 && offset == total_bytes) {
            return None;
        }
        if total_bytes == 0 {
            return Some(ContextSlice {
                key: key.to_string(),
                total_bytes: 0,
                offset: 0,
                limit,
                content: String::new(),
                has_more: false,
                revision: entry.revision,
            });
        }
        // UTF-8 safe boundary clamping
        let safe_start = text.floor_char_boundary(offset);
        let raw_end = offset.saturating_add(limit).min(total_bytes);
        let safe_end = text.floor_char_boundary(raw_end);
        let content = text[safe_start..safe_end].to_string();
        Some(ContextSlice {
            key: key.to_string(),
            total_bytes,
            offset: safe_start,
            limit,
            content,
            has_more: safe_end < total_bytes,
            revision: entry.revision,
        })
    }

    /// Fast in-memory regex scanner over blackboard entry with context lines. A result over
    /// [`MAX_GREP_RESULT_BYTES`] is refused with [`ContextError::GrepTooLarge`].
    pub fn grep(
        &self,
        key: &str,
        pattern: &str,
        context_lines: usize,
        max_matches: usize,
    ) -> Result<Vec<GrepMatch>, ContextError> {
        let limit = MAX_GREP_RESULT_BYTES;
        match self.scan_grep(key, pattern, context_lines, max_matches, limit, false)? {
            (matches, false) => Ok(matches),
            (_, true) => Err(ContextError::GrepTooLarge {
                key: key.to_string(),
                limit,
            }),
        }
    }

    /// The matches that fit in `max_bytes`, and whether something was left out for that reason.
    /// With `share`, a line is given once: the context of a match starts after the lines already
    /// given and stops before the next match, and a first match that is too long is clipped.
    fn scan_grep(
        &self,
        key: &str,
        pattern: &str,
        context_lines: usize,
        max_matches: usize,
        max_bytes: usize,
        share: bool,
    ) -> Result<(Vec<GrepMatch>, bool), ContextError> {
        let regex =
            regex::Regex::new(pattern).map_err(|error| ContextError::Regex(error.to_string()))?;
        let entry = self
            .get(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;
        let text = match entry.value {
            Value::String(s) => s,
            other => other.to_string(),
        };
        let lines: Vec<&str> = text.lines().collect();
        let mut matches = Vec::new();
        let context_lines = context_lines.min(MAX_GREP_CONTEXT_LINES);
        let max_matches = max_matches.min(MAX_GREP_MATCHES);
        let cost = |line: &&str| GREP_LINE_BYTES + line.chars().map(json_bytes).sum::<usize>();
        let (mut used, mut shown) = (0usize, 0usize);

        for (idx, line) in lines.iter().enumerate() {
            if matches.len() >= max_matches {
                break;
            }
            if !regex.is_match(line) {
                continue;
            }
            let mut start = idx.saturating_sub(context_lines);
            let mut end = (idx + context_lines + 1).min(lines.len());
            if share {
                start = start.max(shown).min(idx);
                // the next match gives its own line, unless this is the last one asked for
                if matches.len() + 1 < max_matches {
                    end = lines[idx + 1..end]
                        .iter()
                        .position(|next| regex.is_match(next))
                        .map_or(end, |at| idx + 1 + at);
                }
            }
            let size = GREP_MATCH_BYTES + lines[start..end].iter().map(cost).sum::<usize>();
            if size > max_bytes - used {
                if share && matches.is_empty() {
                    let at = regex.find(line).map_or(0, |found| found.start());
                    matches.push(GrepMatch {
                        line_number: idx + 1,
                        line_text: clip_around(line, at, max_bytes),
                        context_before: Vec::new(),
                        context_after: Vec::new(),
                    });
                }
                return Ok((matches, true));
            }
            used += size;
            shown = end;
            let owned = |part: &[&str]| part.iter().map(|s| s.to_string()).collect();
            matches.push(GrepMatch {
                line_number: idx + 1,
                line_text: line.to_string(),
                context_before: owned(&lines[start..idx]),
                context_after: owned(&lines[idx + 1..end]),
            });
        }
        Ok((matches, false))
    }

    pub fn system_prompt_block(&self) -> String {
        let entries = self.entries.read();
        if entries.is_empty() {
            return String::new();
        }
        let lines = entries
            .values()
            .map(|entry| {
                let value = match &entry.value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let preview: String = value.chars().take(120).collect();
                let preview = if value.chars().count() > 120 {
                    format!("{preview}...")
                } else {
                    preview
                };
                format!("- `{}`: {}", entry.key, preview)
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "[Shared Context Active ({} items)]:\n{lines}",
            entries.len()
        )
    }

    pub fn list_sections(&self, key: &str) -> Result<String, ContextError> {
        let entry = self
            .entries
            .read()
            .get(key)
            .cloned()
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        let text = match &entry.value {
            Value::String(s) => s.as_str(),
            _ => return Ok(format!("Key '{key}' does not contain text.")),
        };

        let headers = parse_markdown_headings(text);
        if headers.is_empty() {
            return Ok(format!(
                "[Blackboard Document Outline: key='{key}' | rev {}]\n(No markdown headings found)",
                entry.revision
            ));
        }

        let mut out = Vec::with_capacity(headers.len() + 1);
        out.push(format!(
            "[Blackboard Document Outline: key='{key}' | {} sections | rev {}]",
            headers.len(),
            entry.revision
        ));

        for h in headers {
            let hashes = "#".repeat(h.level);
            if h.index > 1 {
                out.push(format!(
                    "- {hashes} {} (line {}, index {})",
                    h.title, h.line_number, h.index
                ));
            } else {
                out.push(format!("- {hashes} {} (line {})", h.title, h.line_number));
            }
        }

        Ok(out.join("\n"))
    }

    pub fn read_section(
        &self,
        key: &str,
        heading: &str,
        max_depth: Option<usize>,
        index: Option<usize>,
    ) -> Result<String, ContextError> {
        let entry = self
            .entries
            .read()
            .get(key)
            .cloned()
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        let text = match &entry.value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };

        let headers = parse_markdown_headings(&text);
        let clean_heading = heading.trim().trim_start_matches('#').trim().to_lowercase();
        let target_index = index.unwrap_or(1);

        let target_header_idx = headers
            .iter()
            .position(|h| h.title.to_lowercase() == clean_heading && h.index == target_index)
            .or_else(|| {
                headers.iter().position(|h| {
                    h.title.to_lowercase().contains(&clean_heading)
                        && (index.is_none() || h.index == target_index)
                })
            })
            .ok_or_else(|| ContextError::SectionNotFound {
                key: key.to_string(),
                heading: heading.to_string(),
            })?;

        let target_header = &headers[target_header_idx];
        let start_line = target_header.line_number;
        let target_level = target_header.level;

        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();

        let mut end_line = total_lines;
        for next_h in &headers[target_header_idx + 1..] {
            if next_h.level <= target_level {
                end_line = next_h.line_number.saturating_sub(1);
                break;
            }
            if let Some(md) = max_depth {
                if next_h.level > md {
                    end_line = next_h.line_number.saturating_sub(1);
                    break;
                }
            }
        }

        if start_line > total_lines || start_line > end_line {
            return Ok(format!(
                "[Blackboard Section: key='{key}' heading='{}' | rev {}]\n(Empty section)",
                target_header.title, entry.revision
            ));
        }

        const MAX_LINES: usize = 150;
        const MAX_BYTES: usize = 16_384;

        let mut accumulated_bytes = 0usize;
        let mut actual_end = start_line;
        let mut clamped_by_bytes = false;
        let mut clamped_by_lines = false;

        for line_idx in start_line..=end_line {
            if line_idx - start_line >= MAX_LINES {
                clamped_by_lines = true;
                break;
            }
            let line_len = lines.get(line_idx - 1).map(|l| l.len() + 1).unwrap_or(1);
            if accumulated_bytes + line_len > MAX_BYTES && line_idx > start_line {
                clamped_by_bytes = true;
                break;
            }
            accumulated_bytes += line_len;
            actual_end = line_idx;
        }

        let width = actual_end.to_string().len();
        let mut single_line_clamped = false;

        let mut output = Vec::with_capacity(actual_end - start_line + 4);
        output.push(format!(
            "[Blackboard Section: key='{key}' heading='{}' | Lines {start_line}-{actual_end} of {total_lines} | rev {}]",
            target_header.title, entry.revision
        ));

        for line_idx in start_line..=actual_end {
            let content = lines.get(line_idx - 1).copied().unwrap_or("");
            if content.len() > MAX_BYTES && line_idx == start_line {
                let safe_end = content.floor_char_boundary(MAX_BYTES);
                output.push(format!("{line_idx:>width$} | {}", &content[..safe_end]));
                single_line_clamped = true;
            } else if content.is_empty() {
                output.push(format!("{line_idx:>width$} | "));
            } else {
                output.push(format!("{line_idx:>width$} | {content}"));
            }
        }

        let is_clamped =
            clamped_by_lines || clamped_by_bytes || actual_end < end_line || single_line_clamped;

        if is_clamped {
            let next_start = actual_end + 1;
            output.push(format!(
                "[Output clamped at {MAX_LINES} lines / 16KB. To read next, call: blackboard(action=\"read\", key=\"{key}\", start_line={next_start}, end_line={end_line})]"
            ));
        } else {
            output.push("[End of section]".to_string());
        }

        Ok(output.join("\n"))
    }

    pub fn project_json(&self, key: &str, path: &str) -> Result<String, ContextError> {
        let entry = self
            .entries
            .read()
            .get(key)
            .cloned()
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        let root_val: Value = match &entry.value {
            Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| entry.value.clone()),
            other => other.clone(),
        };

        let segments = normalize_json_path(path);
        let mut current = &root_val;
        for seg in &segments {
            match current {
                Value::Object(map) => {
                    if let Some(child) = map.get(seg) {
                        current = child;
                    } else {
                        return Err(ContextError::JsonPathError {
                            path: path.to_string(),
                            message: format!("Key '{seg}' not found in object"),
                        });
                    }
                }
                Value::Array(arr) => {
                    if let Ok(idx) = seg.parse::<usize>() {
                        if idx < arr.len() {
                            current = &arr[idx];
                        } else {
                            return Err(ContextError::JsonPathError {
                                path: path.to_string(),
                                message: format!(
                                    "Array index {idx} out of bounds (len: {})",
                                    arr.len()
                                ),
                            });
                        }
                    } else if let Some(child) = current.get(seg) {
                        current = child;
                    } else {
                        return Err(ContextError::JsonPathError {
                            path: path.to_string(),
                            message: format!("Invalid array index or key '{seg}'"),
                        });
                    }
                }
                _ => {
                    return Err(ContextError::JsonPathError {
                        path: path.to_string(),
                        message: format!("Cannot navigate through scalar value at segment '{seg}'"),
                    });
                }
            }
        }

        let formatted = match current {
            Value::String(s) => s.clone(),
            _ => serde_json::to_string_pretty(current).unwrap_or_else(|_| current.to_string()),
        };

        let lines: Vec<&str> = formatted.lines().collect();
        const MAX_LINES: usize = 150;
        const MAX_BYTES: usize = 16_384;

        let mut accumulated_bytes = 0usize;
        let mut actual_end = 0usize;
        let mut clamped = false;

        for (idx, line) in lines.iter().enumerate() {
            if idx >= MAX_LINES {
                clamped = true;
                break;
            }
            if accumulated_bytes + line.len() + 1 > MAX_BYTES && idx > 0 {
                clamped = true;
                break;
            }
            accumulated_bytes += line.len() + 1;
            actual_end = idx + 1;
        }

        let mut out = Vec::new();
        out.push(format!(
            "[Blackboard Project: key='{key}' path='{path}' | rev {}]",
            entry.revision
        ));

        for (idx, line) in lines.iter().enumerate().take(actual_end) {
            if line.len() > MAX_BYTES && idx == 0 {
                let safe_end = line.floor_char_boundary(MAX_BYTES);
                out.push(line[..safe_end].to_string());
                clamped = true;
            } else {
                out.push(line.to_string());
            }
        }

        if clamped {
            out.push(format!(
                "[Output clamped at {MAX_LINES} lines / 16KB. Key has {} total lines in projected output]",
                lines.len()
            ));
        }

        Ok(out.join("\n"))
    }

    pub fn patch_json(
        &self,
        key: &str,
        path: &str,
        content: &str,
        author: &str,
        expected_rev: Option<u64>,
    ) -> Result<u64, ContextError> {
        let new_value: Value = serde_json::from_str(content)
            .map_err(|e| ContextError::InvalidJson(format!("Invalid JSON content: {e}")))?;

        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(key)
            .ok_or_else(|| ContextError::NotFound(key.to_string()))?;

        if let Some(exp) = expected_rev {
            if entry.revision != exp {
                return Err(ContextError::Conflict {
                    key: key.to_string(),
                    expected: exp,
                    actual: entry.revision,
                    author: entry.author.clone(),
                    timestamp: entry.timestamp,
                    tail_preview: extract_tail_preview(&entry.value),
                });
            }
        }

        let was_string = matches!(entry.value, Value::String(_));
        let mut root: Value = match &entry.value {
            Value::String(s) => serde_json::from_str(s).map_err(|e| {
                ContextError::InvalidJson(format!("Stored content is not valid JSON: {e}"))
            })?,
            other => other.clone(),
        };

        let segments = normalize_json_path(path);
        if segments.is_empty() {
            root = new_value;
        } else {
            let mut current = &mut root;
            for seg in &segments[..segments.len() - 1] {
                match current {
                    Value::Object(map) => {
                        current = map
                            .get_mut(seg)
                            .ok_or_else(|| ContextError::JsonPathError {
                                path: path.to_string(),
                                message: format!("Key '{seg}' not found in object"),
                            })?;
                    }
                    Value::Array(arr) => {
                        let idx =
                            seg.parse::<usize>()
                                .map_err(|_| ContextError::JsonPathError {
                                    path: path.to_string(),
                                    message: format!("Invalid array index '{seg}'"),
                                })?;
                        if idx >= arr.len() {
                            return Err(ContextError::JsonPathError {
                                path: path.to_string(),
                                message: format!(
                                    "Array index {idx} out of bounds (len: {})",
                                    arr.len()
                                ),
                            });
                        }
                        current = &mut arr[idx];
                    }
                    _ => {
                        return Err(ContextError::JsonPathError {
                            path: path.to_string(),
                            message: format!(
                                "Cannot navigate through scalar value at segment '{seg}'"
                            ),
                        });
                    }
                }
            }

            let last_seg = &segments[segments.len() - 1];
            match current {
                Value::Object(map) => {
                    map.insert(last_seg.clone(), new_value);
                }
                Value::Array(arr) => {
                    let idx =
                        last_seg
                            .parse::<usize>()
                            .map_err(|_| ContextError::JsonPathError {
                                path: path.to_string(),
                                message: format!("Invalid array index '{last_seg}'"),
                            })?;
                    if idx < arr.len() {
                        arr[idx] = new_value;
                    } else if idx == arr.len() {
                        arr.push(new_value);
                    } else {
                        return Err(ContextError::JsonPathError {
                            path: path.to_string(),
                            message: format!(
                                "Array index {idx} out of bounds (len: {})",
                                arr.len()
                            ),
                        });
                    }
                }
                _ => {
                    return Err(ContextError::JsonPathError {
                        path: path.to_string(),
                        message: format!("Parent at '{last_seg}' is not an object or array"),
                    });
                }
            }
        }

        let new_entry_value = if was_string {
            let s = serde_json::to_string_pretty(&root)
                .map_err(|e| ContextError::InvalidJson(e.to_string()))?;
            validate_payload_size(key, s.len())?;
            Value::String(s)
        } else {
            let size = serde_json::to_string(&root).map(|s| s.len()).unwrap_or(0);
            validate_payload_size(key, size)?;
            root
        };

        entry.value = new_entry_value;
        entry.author = author.to_string();
        entry.revision += 1;
        entry.timestamp = now_seconds();
        Ok(entry.revision)
    }

    pub fn export_entries(&self) -> Vec<ContextEntry> {
        self.entries.read().values().cloned().collect()
    }

    pub fn import_entries(&self, entries: Vec<ContextEntry>) {
        let mut map = self.entries.write();
        for entry in entries {
            map.insert(entry.key.clone(), entry);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SectionHeader {
    pub title: String,
    pub level: usize,
    pub line_number: usize,
    pub index: usize,
}

pub fn parse_markdown_headings(text: &str) -> Vec<SectionHeader> {
    let mut headers = Vec::new();
    let mut title_counts: BTreeMap<String, usize> = BTreeMap::new();

    enum Fence {
        Backticks(usize),
        Tildes(usize),
    }
    let mut active_fence: Option<Fence> = None;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line_num = line_idx + 1;
        let trimmed = raw_line.trim_start();

        // Check fence transitions
        match active_fence {
            Some(Fence::Backticks(len)) => {
                let ticks = trimmed.chars().take_while(|&c| c == '`').count();
                if ticks >= len && trimmed[ticks..].trim().is_empty() {
                    active_fence = None;
                }
                continue;
            }
            Some(Fence::Tildes(len)) => {
                let tildes = trimmed.chars().take_while(|&c| c == '~').count();
                if tildes >= len && trimmed[tildes..].trim().is_empty() {
                    active_fence = None;
                }
                continue;
            }
            None => {
                if trimmed.starts_with("```") {
                    let ticks = trimmed.chars().take_while(|&c| c == '`').count();
                    active_fence = Some(Fence::Backticks(ticks));
                    continue;
                } else if trimmed.starts_with("~~~") {
                    let tildes = trimmed.chars().take_while(|&c| c == '~').count();
                    active_fence = Some(Fence::Tildes(tildes));
                    continue;
                }
            }
        }

        // Outside fence: check for ATX heading
        if trimmed.starts_with('#') {
            let hashes = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&hashes) {
                let rest = &trimmed[hashes..];
                if rest.starts_with(' ') || rest.starts_with('\t') || rest.is_empty() {
                    let title = rest.trim().to_string();
                    let count = title_counts.entry(title.to_lowercase()).or_insert(0);
                    *count += 1;
                    let occ_index = *count;
                    headers.push(SectionHeader {
                        title,
                        level: hashes,
                        line_number: line_num,
                        index: occ_index,
                    });
                }
            }
        }
    }
    headers
}

pub fn normalize_json_path(path: &str) -> Vec<String> {
    let mut normalized = String::new();
    let mut in_quote = false;
    let mut quote_char = ' ';

    for ch in path.chars() {
        if in_quote {
            if ch == quote_char {
                in_quote = false;
            } else {
                normalized.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            in_quote = true;
            quote_char = ch;
        } else if ch == '[' || ch == ']' || ch == '/' || ch == '.' {
            normalized.push('.');
        } else if ch == '$' {
            // ignore root identifier
        } else {
            normalized.push(ch);
        }
    }

    normalized
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn compact_messages(
    messages: Vec<ChatMessage>,
    max_messages: usize,
    keep_first: usize,
    keep_last: usize,
) -> Vec<ChatMessage> {
    compact_messages_recoverable(messages, max_messages, keep_first, keep_last).messages
}

/// The omitted conversation turns returned by [`compact_messages_recoverable`].
///
/// Callers that need lossless compaction should persist this archive alongside
/// the compacted history. The identifier is a content digest, so retries of the
/// same compaction produce the same key and cannot silently overwrite a
/// different archive.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContextArchive {
    pub archive_id: String,
    /// Inclusive index of the first archived message in the input history.
    pub start_index: usize,
    /// Exclusive index of the first retained trailing message in the input.
    pub end_index: usize,
    pub messages: Vec<ChatMessage>,
}

/// Result of compacting a history while retaining the omitted turns for
/// persistence or later retrieval.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ContextCompaction {
    pub messages: Vec<ChatMessage>,
    pub archive: Option<ContextArchive>,
}

/// Compact a history and return the omitted messages as a recoverable archive.
///
/// This function does not persist the archive itself. The caller should store
/// `archive` before relying on the anchor in the compacted history. The legacy
/// [`compact_messages`] API remains available for callers that intentionally
/// discard the omitted messages.
pub fn compact_messages_recoverable(
    messages: Vec<ChatMessage>,
    max_messages: usize,
    keep_first: usize,
    keep_last: usize,
) -> ContextCompaction {
    if messages.len() <= max_messages {
        return ContextCompaction {
            messages,
            archive: None,
        };
    }
    let mut first_count = keep_first.min(messages.len());
    let mut archive_end = messages.len().saturating_sub(keep_last);
    for (group_start, group_end) in tool_call_groups(&messages) {
        if group_start < first_count && first_count < group_end {
            first_count = group_end;
        }
        if group_start < archive_end && archive_end < group_end {
            archive_end = group_start;
        }
    }
    // A large tool batch can span both retained horizons. In that case keep
    // the original history rather than send an invalid partial call/result pair.
    if first_count >= archive_end || archive_end > messages.len() {
        return ContextCompaction {
            messages,
            archive: None,
        };
    }
    let elided = archive_end.saturating_sub(first_count);
    if elided == 0 {
        return ContextCompaction {
            messages,
            archive: None,
        };
    }
    let archived_messages = messages[first_count..archive_end].to_vec();
    let archive_id = crate::crypto::hash_sha256(
        &serde_json::to_vec(&archived_messages).expect("ChatMessage serialization is infallible"),
    );
    let archive = ContextArchive {
        archive_id: archive_id.clone(),
        start_index: first_count,
        end_index: archive_end,
        messages: archived_messages,
    };

    let mut compacted = Vec::with_capacity(first_count + (messages.len() - archive_end) + 1);
    compacted.extend_from_slice(&messages[..first_count]);
    compacted.push(ChatMessage::system(format!(
        "[Context Compaction: {elided} messages archived as {archive_id}. The caller retains the full archive and can restore it when needed.]"
    )));
    compacted.extend_from_slice(&messages[archive_end..]);
    ContextCompaction {
        messages: compacted,
        archive: Some(archive),
    }
}

fn tool_call_groups(messages: &[ChatMessage]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    for (start, message) in messages.iter().enumerate() {
        if message.role != "assistant" {
            continue;
        }
        let Some(calls) = message
            .tool_calls
            .as_ref()
            .filter(|calls| !calls.is_empty())
        else {
            continue;
        };
        let call_ids = calls
            .iter()
            .map(|call| call.id.as_str())
            .collect::<HashSet<_>>();
        let mut matched = HashSet::new();
        let mut end = start + 1;
        for (index, output) in messages.iter().enumerate().skip(start + 1) {
            if output.role == "tool" {
                if let Some(id) = output.tool_call_id.as_deref() {
                    if call_ids.contains(id) {
                        matched.insert(id);
                        end = index + 1;
                    }
                }
            }
            if matched.len() == call_ids.len() {
                break;
            }
        }
        if matched.len() != call_ids.len() {
            end = messages.len();
        }
        groups.push((start, end));
    }
    groups
}

type DocumentIndexCache = Arc<RwLock<BTreeMap<String, (u64, u64, Arc<DocumentIndex>)>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn history(count: usize) -> Vec<ChatMessage> {
        (0..count)
            .map(|index| ChatMessage::user(format!("message-{index}")))
            .collect()
    }

    #[test]
    fn compaction_keeps_tool_calls_and_their_results_as_atomic_groups() {
        let mut first_call = ChatMessage::assistant("");
        first_call.tool_calls = Some(vec![
            ToolCall {
                id: "a".into(),
                name: "search".into(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                id: "b".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            },
        ]);
        let mut second_call = ChatMessage::assistant("");
        second_call.tool_calls = Some(vec![ToolCall {
            id: "c".into(),
            name: "search".into(),
            arguments: serde_json::json!({}),
        }]);
        let messages = vec![
            ChatMessage::system("system"),
            ChatMessage::user("question"),
            first_call,
            ChatMessage::tool("first result", "a", Some("search".into())),
            ChatMessage::tool("second result", "b", Some("read".into())),
            ChatMessage::assistant("thinking"),
            ChatMessage::user("follow up"),
            second_call,
            ChatMessage::tool("latest result", "c", Some("search".into())),
            ChatMessage::assistant("final"),
        ];

        let compacted = compact_messages_recoverable(messages, 5, 3, 2);
        let mut pending = HashSet::new();
        for message in &compacted.messages {
            if let Some(calls) = &message.tool_calls {
                pending.extend(calls.iter().map(|call| call.id.clone()));
            }
            if message.role == "tool" {
                let id = message
                    .tool_call_id
                    .as_ref()
                    .expect("tool output has an id");
                assert!(
                    pending.remove(id),
                    "tool result must retain its matching call"
                );
            }
        }
        assert!(
            pending.is_empty(),
            "retained tool calls must retain all results"
        );
        assert!(compacted.archive.is_some());
    }

    #[test]
    fn recoverable_compaction_returns_exact_omitted_messages_and_anchor() {
        let original = history(8);
        let compacted = compact_messages_recoverable(original.clone(), 5, 2, 2);
        assert_eq!(compacted.messages.len(), 5);
        assert_eq!(&compacted.messages[..2], &original[..2]);
        assert_eq!(&compacted.messages[3..], &original[6..]);

        let archive = compacted.archive.expect("archive should be available");
        assert_eq!(archive.start_index, 2);
        assert_eq!(archive.end_index, 6);
        assert_eq!(archive.messages, original[2..6]);
        let anchor = compacted.messages[2].text();
        assert!(anchor.contains(&archive.archive_id));
        assert!(anchor.contains("4 messages archived"));
    }

    #[test]
    fn recoverable_compaction_archive_id_is_content_addressed() {
        let first = compact_messages_recoverable(history(8), 5, 2, 2);
        let second = compact_messages_recoverable(history(8), 5, 2, 2);
        assert_eq!(
            first.archive.unwrap().archive_id,
            second.archive.unwrap().archive_id
        );
    }

    #[test]
    fn recoverable_compaction_without_elision_has_no_archive() {
        let original = history(3);
        let result = compact_messages_recoverable(original.clone(), 3, 1, 1);
        assert_eq!(result.messages, original);
        assert!(result.archive.is_none());
    }

    #[test]
    fn legacy_compaction_keeps_its_message_shape() {
        let compacted = compact_messages(history(8), 5, 2, 2);
        assert_eq!(compacted.len(), 5);
        assert!(compacted[2]
            .text()
            .starts_with("[Context Compaction: 4 messages archived as "));
    }

    #[test]
    fn test_context_store_threshold_gating_and_line_slicing() {
        let store = ContextStore::new();
        // Entry with 10 lines (< 300 threshold)
        let short_content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        store
            .set(
                "short.txt",
                Value::String(short_content),
                "agent",
                "desc",
                None,
            )
            .unwrap();

        // Rule 1: Threshold gating (< 300 lines) returns full content
        let slice = store.read_line_range("short.txt", 3, 5).unwrap();
        assert_eq!(slice.start_line, 1);
        assert_eq!(slice.end_line, 10);
        assert_eq!(slice.total_lines, 10);
        assert!(!slice.has_more);

        // Entry with 500 lines (> 300 threshold)
        let long_content = (1..=500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        store
            .set(
                "long.txt",
                Value::String(long_content),
                "agent",
                "desc",
                None,
            )
            .unwrap();

        let slice = store.read_line_range("long.txt", 50, 60).unwrap();
        assert_eq!(slice.start_line, 50);
        assert_eq!(slice.end_line, 60);
        assert_eq!(slice.total_lines, 500);
        assert!(slice.has_more);
        assert!(slice.content.starts_with("line 50"));
        assert!(slice.content.ends_with("line 60"));

        // Out of bounds checks
        assert!(store.read_line_range("long.txt", 0, 10).is_none());
        assert!(store.read_line_range("long.txt", 501, 600).is_none());
        assert!(store.read_line_range("nonexistent.txt", 1, 10).is_none());
    }

    #[test]
    fn test_context_store_byte_slicing_and_utf8_safety() {
        let store = ContextStore::new();
        let content = "Hello 🦀 Rust World 🚀!";
        store
            .set(
                "utf8.txt",
                Value::String(content.to_string()),
                "agent",
                "desc",
                None,
            )
            .unwrap();

        let slice = store.read_byte_slice("utf8.txt", 0, 5).unwrap();
        assert_eq!(slice.content, "Hello");
        assert!(slice.has_more);

        // Attempting to slice in the middle of a 4-byte emoji (🦀 is 4 bytes at offset 6..10)
        // offset 7 is inside 🦀. floor_char_boundary will clamp safely to 6!
        let slice = store.read_byte_slice("utf8.txt", 7, 10).unwrap();
        assert_eq!(slice.offset, 6);
        assert!(slice.content.starts_with("🦀"));

        // Out of bounds
        assert!(store.read_byte_slice("utf8.txt", 1000, 10).is_none());
    }

    #[test]
    fn test_context_store_grep_with_context_lines() {
        let store = ContextStore::new();
        let log = r#"2026-11-07 10:00:00 INFO Starting service
2026-11-07 10:00:01 DEBUG Connecting to DB
2026-11-07 10:00:02 ERROR DB connection timeout
2026-11-07 10:00:03 WARN Retrying DB connection
2026-11-07 10:00:04 INFO DB connected"#;
        store
            .set(
                "server.log",
                Value::String(log.to_string()),
                "agent",
                "logs",
                None,
            )
            .unwrap();

        let matches = store.grep("server.log", "ERROR", 1, 10).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].line_number, 3);
        assert_eq!(
            matches[0].line_text,
            "2026-11-07 10:00:02 ERROR DB connection timeout"
        );
        assert_eq!(
            matches[0].context_before,
            vec!["2026-11-07 10:00:01 DEBUG Connecting to DB"]
        );
        assert_eq!(
            matches[0].context_after,
            vec!["2026-11-07 10:00:03 WARN Retrying DB connection"]
        );

        // Regex syntax error
        assert!(store.grep("server.log", "[unclosed", 1, 10).is_err());
    }

    #[test]
    fn test_context_store_occ_and_revision_counters() {
        let store = ContextStore::new();

        // Initial set has revision 1
        let rev1 = store
            .set("doc", Value::String("v1".into()), "agent_a", "test", None)
            .unwrap();
        assert_eq!(rev1, 1);
        assert_eq!(store.get("doc").unwrap().revision, 1);

        // Second set without OCC increments to 2
        let rev2 = store
            .set("doc", Value::String("v2".into()), "agent_b", "test", None)
            .unwrap();
        assert_eq!(rev2, 2);
        assert_eq!(store.get("doc").unwrap().revision, 2);

        // OCC update with matching expected_rev succeeds
        let rev3 = store
            .set_with_occ(
                "doc",
                Value::String("v3".into()),
                "agent_a",
                "test",
                None,
                Some(2),
            )
            .unwrap();
        assert_eq!(rev3, 3);

        // OCC update with stale expected_rev fails with Conflict error
        let conflict = store.set_with_occ(
            "doc",
            Value::String("v4".into()),
            "agent_c",
            "test",
            None,
            Some(2),
        );
        match conflict {
            Err(ContextError::Conflict {
                key,
                expected,
                actual,
                author,
                timestamp,
                tail_preview,
            }) => {
                assert_eq!(key, "doc");
                assert_eq!(expected, 2);
                assert_eq!(actual, 3);
                assert_eq!(author, "agent_a");
                assert!(timestamp > 0.0);
                assert_eq!(tail_preview, "v3");
            }
            other => panic!("expected conflict error, got: {other:?}"),
        }
    }

    #[test]
    fn test_context_store_append_and_occ() {
        let store = ContextStore::new();
        store
            .set(
                "log",
                Value::String("first line".into()),
                "agent_a",
                "log",
                None,
            )
            .unwrap();

        let rev = store
            .append("log", "second line", "agent_b", Some(1))
            .unwrap();
        assert_eq!(rev, 2);

        let entry = store.get("log").unwrap();
        assert_eq!(
            match entry.value {
                Value::String(s) => s,
                _ => panic!(),
            },
            "first line\nsecond line"
        );
        assert_eq!(entry.author, "agent_b");

        // Stale revision fails
        let conflict = store.append("log", "third line", "agent_c", Some(1));
        assert!(matches!(conflict, Err(ContextError::Conflict { .. })));

        // Missing key fails
        let missing = store.append("unknown", "content", "agent_a", None);
        assert!(matches!(missing, Err(ContextError::NotFound(_))));
    }

    #[test]
    fn test_context_store_replace_lines_and_blank_handling() {
        let store = ContextStore::new();
        let content = "line 1\nline 2\nline 3\nline 4";
        store
            .set("doc", Value::String(content.into()), "author1", "doc", None)
            .unwrap();

        // Replace lines 2..=3 with single line
        let rev = store
            .replace_lines("doc", 2, 3, "replaced 2 and 3", "author2", Some(1))
            .unwrap();
        assert_eq!(rev, 2);
        let text = match store.get("doc").unwrap().value {
            Value::String(s) => s,
            _ => panic!(),
        };
        assert_eq!(text, "line 1\nreplaced 2 and 3\nline 4");

        // Replace with multi-line including empty lines
        store
            .replace_lines("doc", 2, 2, "new 2a\n\nnew 2b", "author3", None)
            .unwrap();
        let text2 = match store.get("doc").unwrap().value {
            Value::String(s) => s,
            _ => panic!(),
        };
        assert_eq!(text2, "line 1\nnew 2a\n\nnew 2b\nline 4");

        // Out of bounds check
        let oob = store.replace_lines("doc", 10, 15, "overflow", "author4", None);
        assert!(matches!(oob, Err(ContextError::OutOfBounds { .. })));

        // Invalid range check
        let inv = store.replace_lines("doc", 3, 2, "backwards", "author4", None);
        assert!(matches!(inv, Err(ContextError::InvalidRange { .. })));
    }

    #[test]
    fn test_delete_with_occ() {
        let store = ContextStore::new();
        store
            .set("key1", Value::String("val".into()), "agent_a", "desc", None)
            .unwrap();

        // Delete with wrong revision fails
        let conflict = store.delete_with_occ("key1", "agent_b", Some(99));
        assert!(matches!(conflict, Err(ContextError::Conflict { .. })));
        assert!(store.has("key1"));

        // Delete with correct revision succeeds
        let deleted_rev = store.delete_with_occ("key1", "agent_b", Some(1)).unwrap();
        assert_eq!(deleted_rev, 1);
        assert!(!store.has("key1"));

        // Delete non-existent key fails
        let not_found = store.delete_with_occ("key1", "agent_b", None);
        assert!(matches!(not_found, Err(ContextError::NotFound(_))));
    }

    #[test]
    fn test_payload_too_large_ceiling() {
        let store = ContextStore::new();
        let huge_str = "x".repeat(MAX_KEY_PAYLOAD_BYTES + 10);

        let err = store.set_with_occ(
            "huge",
            Value::String(huge_str.clone()),
            "agent_a",
            "",
            None,
            None,
        );
        assert!(matches!(err, Err(ContextError::PayloadTooLarge { .. })));

        // Append ceiling check
        store
            .set("key", Value::String("small".into()), "agent_a", "", None)
            .unwrap();
        let append_err = store.append("key", &huge_str, "agent_b", None);
        assert!(matches!(
            append_err,
            Err(ContextError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn test_markdown_fence_immunity_and_section_reading() {
        let doc = r#"# Document Title
This is introduction text.

```python
# This is a Python comment inside code block, NOT a markdown heading!
def test():
    pass
```

~~~
# Another comment inside tildes block
x = 1
~~~

## Architecture
Overview of architecture.

### Storage Engine
Details on storage.

### Storage Engine
Duplicate heading for secondary subsystem.

## Deployment
How to deploy.
"#;
        let store = ContextStore::new();
        store
            .set("spec.md", Value::String(doc.into()), "author", "doc", None)
            .unwrap();

        // Outline listing should find only real headings
        let outline = store.list_sections("spec.md").unwrap();
        assert!(outline.contains("# Document Title"));
        assert!(outline.contains("## Architecture"));
        assert!(outline.contains("### Storage Engine (line 18)"));
        assert!(outline.contains("### Storage Engine (line 21, index 2)"));
        assert!(outline.contains("## Deployment"));
        assert!(!outline.contains("Python comment"));
        assert!(!outline.contains("Another comment"));

        // Read section extracts all child sections up to equal/higher rank
        let arch_section = store
            .read_section("spec.md", "Architecture", None, None)
            .unwrap();
        assert!(arch_section.contains("Overview of architecture"));
        assert!(arch_section.contains("### Storage Engine"));
        assert!(arch_section.contains("Details on storage"));
        assert!(!arch_section.contains("## Deployment"));

        // Read section with max_depth=2 stops before depth 3
        let shallow_arch = store
            .read_section("spec.md", "Architecture", Some(2), None)
            .unwrap();
        assert!(shallow_arch.contains("Overview of architecture"));
        assert!(!shallow_arch.contains("Details on storage"));

        // Disambiguate duplicate heading by index
        let sec2 = store
            .read_section("spec.md", "Storage Engine", None, Some(2))
            .unwrap();
        assert!(sec2.contains("Duplicate heading for secondary subsystem"));
        assert!(!sec2.contains("Details on storage"));
    }

    #[test]
    fn test_json_normalization_projection_and_patching() {
        let json_text = r#"{
  "service": "auth",
  "ports": [8080, 8443],
  "users": [
    {"id": 1, "name": "Alice", "role": "admin"},
    {"id": 2, "name": "Bob", "role": "user"}
  ],
  "config": {
    "rate_limit": 100
  }
}"#;
        let store = ContextStore::new();
        store
            .set(
                "config.json",
                Value::String(json_text.into()),
                "admin",
                "config",
                None,
            )
            .unwrap();

        // Normalized paths: dot notation, bracket notation, RFC 6901
        let p1 = store.project_json("config.json", "users.0.name").unwrap();
        assert!(p1.contains("Alice"));

        let p2 = store
            .project_json("config.json", "$.users[0].name")
            .unwrap();
        assert!(p2.contains("Alice"));

        let p3 = store.project_json("config.json", "/users/1/role").unwrap();
        assert!(p3.contains("user"));

        // Patching in-place
        let rev = store
            .patch_json("config.json", "config.rate_limit", "500", "admin", Some(1))
            .unwrap();
        assert_eq!(rev, 2);

        let p4 = store
            .project_json("config.json", "config.rate_limit")
            .unwrap();
        assert!(p4.contains("500"));

        // Patching array element
        store
            .patch_json(
                "config.json",
                "users[1]['role']",
                "\"admin\"",
                "admin",
                Some(2),
            )
            .unwrap();
        let p5 = store.project_json("config.json", "users.1.role").unwrap();
        assert!(p5.contains("admin"));

        // Invalid JSON content in patch fails
        let invalid_json = store.patch_json("config.json", "service", "{broken", "admin", None);
        assert!(matches!(invalid_json, Err(ContextError::InvalidJson(_))));
    }

    #[test]
    fn formatted_context_operations_are_shared_and_preserve_bounded_output() {
        let store = ContextStore::new();
        store
            .set(
                "doc",
                Value::String("alpha\nbeta 42\ngamma".into()),
                "test",
                "",
                None,
            )
            .unwrap();
        let slice = store.read_formatted_slice("doc", 2, Some(2)).unwrap();
        assert!(slice.contains("Lines 2-2 of 3 | rev 1"));
        assert!(slice.contains("2 | beta 42"));
        assert!(slice.contains("[End of requested slice]"));
        let search = store.search_formatted("doc", "42", false, 10).unwrap();
        assert!(search.contains("Match at line 2:"));
        assert!(search.contains("1 | alpha"));
        assert!(search.contains("3 | gamma"));
        let regex = store
            .search_formatted("doc", r"beta\s+42", true, 10)
            .unwrap();
        assert!(regex.contains("Match at line 2:"));
        assert!(store
            .list_formatted()
            .contains("- doc: 3 lines (19 bytes) [rev 1]"));
    }

    #[test]
    fn a_query_with_an_empty_label_is_named_like_one_without_a_label() {
        let store = ContextStore::new();
        store
            .set("doc", Value::String("alpha\nbeta".into()), "test", "", None)
            .unwrap();
        let compare = |query: Value| {
            store.blackboard_action(
                &json!({"action": "compare", "key": "doc", "queries": [query]}),
                "agent",
            )
        };
        let unnamed = compare(json!({"query": "alpha"}));
        assert!(unnamed.contains("query:"), "{unnamed}");
        assert_eq!(compare(json!({"label": "", "query": "alpha"})), unnamed);
    }

    #[test]
    fn blackboard_action_owns_default_key_and_empty_search_tolerance() {
        let store = ContextStore::new();
        store
            .set("doc", Value::String("alpha\nbeta".into()), "test", "", None)
            .unwrap();

        let inspect =
            store.blackboard_action(&json!({"action":"inspect", "default_key":"doc"}), "agent");
        assert!(inspect.contains("alpha"));

        let empty_search = store.blackboard_action(
            &json!({"action":"search", "default_key":"doc", "query":"  "}),
            "agent",
        );
        assert_eq!(
            empty_search,
            "Provide a search query, or pass labeled queries for batch comparison."
        );

        let tolerant_search = store.blackboard_action(
            &json!({"action":"search", "default_key":"doc", "query":"", "queries":[{"label":"a","query":"alpha"}]}),
            "agent",
        );
        assert!(tolerant_search.contains("alpha"));
    }

    #[test]
    fn notes_remembered_at_the_same_time_are_all_kept() {
        const WRITERS: usize = 8;
        const NOTES: usize = 5;
        // Many rounds, so that two writers meet in at least one.
        for _ in 0..200 {
            let store = ContextStore::new();
            let barrier = std::sync::Barrier::new(WRITERS);
            std::thread::scope(|scope| {
                for writer in 0..WRITERS {
                    let (store, barrier) = (&store, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        for note in 0..NOTES {
                            let args =
                                json!({"action": "remember", "note": format!("{writer}:{note}")});
                            store.blackboard_action(&args, "agent");
                        }
                    });
                }
            });
            let notes = store.get("evidence_notes").unwrap().value;
            assert_eq!(notes.as_array().unwrap().len(), WRITERS * NOTES);
        }
    }

    #[test]
    fn grep_of_a_missing_key_says_the_key_is_missing() {
        let store = ContextStore::new();
        assert_eq!(
            store.grep("absent", "x", 0, 1).unwrap_err().to_string(),
            "Key 'absent' not found in context store"
        );
    }

    #[test]
    fn tool_calls_may_add_keys_only_up_to_the_limit() {
        let store = ContextStore::new();
        for n in 0..MAX_MODEL_KEYS {
            store
                .set(&format!("k{n}"), json!("v"), "a", "", None)
                .unwrap();
        }
        for refused in [
            store.context_tool_action("write_context", &json!({"key":"new","value":"v"}), "a"),
            store.blackboard_action(&json!({"action":"write","key":"new","content":"v"}), "a"),
            store.blackboard_action(&json!({"action":"remember","note":"n"}), "a"),
        ] {
            assert!(refused.contains("context store is full"), "{refused}");
        }
        assert_eq!(store.export_entries().len(), MAX_MODEL_KEYS);
        let replaced =
            store.blackboard_action(&json!({"action":"write","key":"k0","content":"w"}), "a");
        assert!(replaced.starts_with("Successfully"), "{replaced}");
    }

    #[test]
    fn tool_calls_may_fill_the_store_only_up_to_the_byte_limit() {
        let store = ContextStore::new();
        let big = "x".repeat(MAX_KEY_PAYLOAD_BYTES);
        for n in 0..6 {
            store
                .set(&format!("k{n}"), json!(big), "a", "", None)
                .unwrap();
        }
        // 60 MiB are held: one more of 10 MiB is over, a small one is not.
        for refused in [
            store.context_tool_action("write_context", &json!({"key":"new","value":big}), "a"),
            store.blackboard_action(&json!({"action":"write","key":"new","content":big}), "a"),
        ] {
            assert!(refused.contains("context store is full"), "{refused}");
        }
        store
            .set(
                "rest",
                json!("x".repeat(4 * 1024 * 1024 - 64)),
                "a",
                "",
                None,
            )
            .unwrap();
        let text = "y".repeat(100);
        for refused in [
            store.blackboard_action(&json!({"action":"append","key":"k0","content":text}), "a"),
            store.blackboard_action(
                &json!({"action":"replace_lines","key":"k0","start_line":1,"end_line":1,"content":big}),
                "a",
            ),
        ] {
            assert!(refused.contains("context store is full"), "{refused}");
        }
        // Making a value shorter, and deleting a key, are not refused.
        for done in [
            store.blackboard_action(&json!({"action":"write","key":"k0","content":"short"}), "a"),
            store.blackboard_action(&json!({"action":"delete","key":"k1"}), "a"),
        ] {
            assert!(done.starts_with("Successfully"), "{done}");
        }
    }

    #[test]
    fn the_largest_and_smallest_numbers_of_a_call_are_answered() {
        let store = ContextStore::new();
        store
            .set("k", json!("one\ntwo\nthree"), "a", "", None)
            .unwrap();
        store
            .set("md", json!("# A\ntext\n## B\nmore"), "a", "", None)
            .unwrap();
        for count in [0, 1, usize::MAX - 1, usize::MAX] {
            store.grep("k", ".", count, count).unwrap();
            for offset in [0, 1, usize::MAX] {
                store.read_byte_slice("k", offset, count);
            }
            store.read_line_range("k", count, count);
            let _ = store.read_formatted_slice("k", count, Some(count));
            store.search_formatted("k", "o", false, count).unwrap();
            let _ = store.read_section("md", "A", Some(count), Some(count));
        }
        assert_eq!(
            store.read_byte_slice("k", 1, usize::MAX).unwrap().content,
            "ne\ntwo\nthree"
        );
        let grep = &store.grep("k", "one", usize::MAX, 1).unwrap()[0];
        assert_eq!(grep.context_after, ["two", "three"]);

        for count in [0, u64::MAX] {
            store.context_tool_action(
                "grep_context",
                &json!({"key": "k", "pattern": ".", "context_lines": count}),
                "a",
            );
            store.context_tool_action(
                "read_context_slice",
                &json!({"key": "k", "start_line": count, "end_line": count}),
                "a",
            );
            for action in [
                "grep",
                "search",
                "compare",
                "read",
                "section",
                "replace_lines",
            ] {
                store.blackboard_action(
                    &json!({"action": action, "key": "md", "pattern": ".", "query": "text",
                        "queries": [{"label": "q", "query": "text"}], "heading": "A",
                        "content": "x", "context_lines": count, "max_matches": count,
                        "limit": count, "limit_each": count, "start_line": count,
                        "end_line": count, "max_depth": count, "index": count}),
                    "a",
                );
            }
        }
    }

    #[test]
    fn a_grep_returns_a_bounded_number_of_matches_and_context_lines() {
        let store = ContextStore::new();
        store
            .set(
                "k",
                json!("x\n".repeat(MAX_GREP_MATCHES + 200)),
                "a",
                "",
                None,
            )
            .unwrap();
        let matches = store.grep("k", "x", usize::MAX, usize::MAX).unwrap();
        assert_eq!(matches.len(), MAX_GREP_MATCHES);
        let middle = &matches[500];
        assert_eq!(middle.context_before.len(), MAX_GREP_CONTEXT_LINES);
        assert_eq!(middle.context_after.len(), MAX_GREP_CONTEXT_LINES);
    }

    #[test]
    fn a_grep_of_long_lines_is_bounded_in_bytes() {
        let store = ContextStore::new();
        let lines = vec!["x".repeat(10_000); 1_000].join("\n");
        store.set("k", json!(lines), "a", "", None).unwrap();

        let error = store.grep("k", ".", 100, MAX_GREP_MATCHES).unwrap_err();
        assert!(
            matches!(error, ContextError::GrepTooLarge { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("context_lines"), "{error}");
        assert_eq!(store.grep("k", ".", 0, 10).unwrap().len(), 10);

        for output in [
            store.blackboard_action(
                &json!({"action":"grep","key":"k","pattern":".","context_lines":100,"max_matches":1000}),
                "a",
            ),
            store.context_tool_action("grep_context", &json!({"key":"k","pattern":"."}), "a"),
        ] {
            assert!(output.len() < MAX_GREP_TOOL_BYTES + 1_000, "{}", output.len());
            assert!(output.contains("Output cut at"), "{output:.200}");
            assert!(output.contains("Narrow the search"), "{output:.200}");
        }
    }

    #[test]
    fn a_grep_tool_call_clips_one_long_line_around_the_match() {
        let store = ContextStore::new();
        let line = format!(
            "{}needle{}",
            "a".repeat(1_000_000),
            "\u{1}".repeat(1_000_000)
        );
        store.set("k", json!(line), "a", "", None).unwrap();
        for output in [
            store.blackboard_action(&json!({"action":"grep","key":"k","pattern":"needle"}), "a"),
            store.context_tool_action("grep_context", &json!({"key":"k","pattern":"needle"}), "a"),
        ] {
            assert!(
                output.len() < MAX_GREP_TOOL_BYTES + 1_000,
                "{}",
                output.len()
            );
            assert!(output.contains("needle"), "{output:.300}");
            assert!(output.contains("Output cut at"), "{output:.300}");
        }
    }

    #[test]
    fn a_grep_tool_call_gives_each_line_once() {
        let store = ContextStore::new();
        store
            .set("k", json!("a\nhit one\nb\nhit two\nc"), "a", "", None)
            .unwrap();
        let output = store.blackboard_action(
            &json!({"action":"grep","key":"k","pattern":"hit","context_lines":2}),
            "a",
        );
        let found: Vec<GrepMatch> = serde_json::from_str(&output).unwrap();
        assert_eq!(found[0].context_before, ["a"]);
        assert_eq!(found[0].context_after, ["b"]);
        assert!(found[1].context_before.is_empty(), "{output}");
        assert_eq!(found[1].context_after, ["c"]);
        // the store's own grep gives each match its whole window
        let whole = store.grep("k", "hit", 2, 20).unwrap();
        assert_eq!(whole[1].context_before, ["hit one", "b"]);
    }

    #[test]
    fn setting_a_value_over_the_ceiling_is_an_error_and_changes_nothing() {
        let store = ContextStore::new();
        store.set("k", json!("kept"), "a", "", None).unwrap();
        let over = json!("x".repeat(MAX_KEY_PAYLOAD_BYTES + 1));
        assert_eq!(
            store.set("k", over, "a", "", None),
            Err(ContextError::PayloadTooLarge {
                key: "k".to_string(),
                size: MAX_KEY_PAYLOAD_BYTES + 1,
                limit: MAX_KEY_PAYLOAD_BYTES,
            })
        );
        assert_eq!(store.get("k").unwrap().value, json!("kept"));
    }
}

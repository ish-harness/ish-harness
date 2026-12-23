use std::collections::HashMap;

use async_trait::async_trait;

use crate::types::{ChatMessage, MessagePart};

use super::ToolBackend;

pub const CONTEXT_ARCHIVE_TOOL_NAME: &str = "ish_read_context_archive";
pub(crate) const CONTEXT_ARCHIVE_KEY_PREFIX: &str = "context_archive_";
const CONTEXT_ARCHIVE_PAGE_SIZE: usize = 20;
const CONTEXT_ARCHIVE_PAGE_LIMIT: usize = 100;

pub fn is_context_archive_key(key: &str) -> bool {
    let Some(digest) = key.strip_prefix(CONTEXT_ARCHIVE_KEY_PREFIX) else {
        return false;
    };
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn context_archive_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": CONTEXT_ARCHIVE_TOOL_NAME,
            "description": "Read a page of what ISH took out of the conversation: turns removed by a compaction, or the whole text of a tool result that was cut. Use the exact archive_id shown there. A page holds at most 12,000 characters of text; to go on, pass its next_offset and next_char_offset.",
            "parameters": {
                "type": "object",
                "properties": {
                    "archive_id": {
                        "type": "string",
                        "description": "The exact context_archive_<sha256> identifier shown in the conversation."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Zero-based message offset; defaults to 0."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": CONTEXT_ARCHIVE_PAGE_LIMIT,
                        "description": "Number of messages to read; defaults to 20 and is capped at 100."
                    },
                    "char_offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Start this many characters into the text of the first message; defaults to 0."
                    }
                },
                "required": ["archive_id"],
                "additionalProperties": false
            }
        }
    })
}

pub fn read_context_archive(
    arguments: &serde_json::Value,
    source_data: &HashMap<String, String>,
) -> Result<String, String> {
    let object = arguments.as_object().ok_or_else(|| {
        "ToolArgumentsError: archive reader arguments must be an object".to_string()
    })?;
    let archive_id = object
        .get("archive_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "ToolArgumentsError: archive_id must be a string".to_string())?;
    let key = archive_id
        .strip_prefix("$SOURCE_DATA:")
        .unwrap_or(archive_id);
    if !is_context_archive_key(key) {
        return Err("ContextArchiveError: archive_id is not a valid context archive handle".into());
    }
    let serialized = source_data.get(key).ok_or_else(|| {
        "ContextArchiveError: context archive is missing or does not belong to this run".to_string()
    })?;
    let messages: Vec<ChatMessage> = serde_json::from_str(serialized)
        .map_err(|error| format!("ContextArchiveError: stored archive is invalid: {error}"))?;
    let digest = crate::crypto::hash_sha256(
        &serde_json::to_vec(&messages)
            .map_err(|error| format!("ContextArchiveError: cannot verify archive: {error}"))?,
    );
    let expected_digest = key
        .strip_prefix(CONTEXT_ARCHIVE_KEY_PREFIX)
        .expect("archive key was validated above");
    if digest != expected_digest {
        return Err("ContextArchiveError: archived context failed its content hash check".into());
    }

    let offset = object
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let limit = match object.get("limit") {
        None => CONTEXT_ARCHIVE_PAGE_SIZE,
        Some(value) => {
            let limit = value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    "ToolArgumentsError: limit must be a positive integer".to_string()
                })?;
            if limit == 0 || limit > CONTEXT_ARCHIVE_PAGE_LIMIT {
                return Err(format!(
                    "ToolArgumentsError: limit must be between 1 and {CONTEXT_ARCHIVE_PAGE_LIMIT}"
                ));
            }
            limit
        }
    };
    let start = offset.min(messages.len());
    let end = start.saturating_add(limit).min(messages.len());
    let char_offset = object
        .get("char_offset")
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0);
    let (page, end, next_char) = text_page(&messages[start..end], char_offset);
    let end = start + end;
    serde_json::to_string(&serde_json::json!({
        "archive_id": key,
        "offset": start,
        "total_messages": messages.len(),
        "messages": page,
        "next_offset": (end < messages.len()).then_some(end),
        "next_char_offset": next_char,
    }))
    .map_err(|error| format!("ContextArchiveError: failed to encode archive page: {error}"))
}

/// The most characters of message text one page holds: a page must not fill the context that what
/// it reads was taken out of.
const CONTEXT_ARCHIVE_PAGE_CHARS: usize = ish_caps::output_cap::OUTPUT_INLINE_LIMIT;

/// The messages of one page, starting `skip` characters into the text of the first; the index the
/// next page starts at, and how many characters into that message when this page ends inside it.
fn text_page(messages: &[ChatMessage], skip: usize) -> (Vec<ChatMessage>, usize, Option<usize>) {
    let mut page: Vec<ChatMessage> = Vec::new();
    let mut room = CONTEXT_ARCHIVE_PAGE_CHARS;
    for (index, message) in messages.iter().enumerate() {
        let text = message.text();
        let skip = if index == 0 { skip } else { 0 };
        let left = text.chars().count().saturating_sub(skip);
        if skip == 0 && left <= room {
            room -= left;
            page.push(message.clone());
            continue;
        }
        // A message that does not fit starts a page of its own.
        if !page.is_empty() {
            return (page, index, None);
        }
        let part: String = text.chars().skip(skip).take(room).collect();
        let mut content = vec![MessagePart::text(part)];
        if skip == 0 {
            let others = message.content.iter();
            content.extend(
                others
                    .filter(|part| !matches!(part, MessagePart::Text { .. }))
                    .cloned(),
            );
        }
        page.push(ChatMessage {
            content,
            ..message.clone()
        });
        if left > room {
            return (page, index, Some(skip + room));
        }
        room -= left;
    }
    (page, messages.len(), None)
}

/// `text`, a tool's result, as the model gets it when it may hold `limit` characters: a longer one
/// is its first third, a marker that says where the rest is, and its last two thirds, with the
/// whole result as an archive (its key and its messages). `None`: it fits.
pub(crate) fn cut_tool_result(
    tool: &str,
    text: &str,
    limit: usize,
) -> Option<(String, String, String)> {
    let total = text.chars().count();
    if limit == 0 || total <= limit {
        return None;
    }
    let messages = [ChatMessage {
        role: "tool".to_string(),
        content: vec![MessagePart::text(text)],
        name: Some(tool.to_string()),
        tool_calls: None,
        tool_call_id: None,
    }];
    let archive = serde_json::to_string(&messages).ok()?;
    // (The key is the hash of the text: an archive with a known key is not stored again.)
    let digest = crate::crypto::hash_sha256(archive.as_bytes());
    let key = format!("{CONTEXT_ARCHIVE_KEY_PREFIX}{digest}");
    let head = limit / 3;
    let note = format!(
        "for the full result call `{CONTEXT_ARCHIVE_TOOL_NAME}` with `archive_id` {key}, and `char_offset` to start further on"
    );
    let view = crate::compaction::head_tail_chars(text, limit, head, limit - head, &note);
    Some((view, key, archive))
}

pub struct ContextArchiveTool;

#[async_trait]
impl ToolBackend for ContextArchiveTool {
    fn name(&self) -> &str {
        CONTEXT_ARCHIVE_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Read paginated messages from this run's archived conversation context."
    }

    async fn call(&self, _arguments: serde_json::Value) -> Result<String, String> {
        Err("ContextArchiveError: archive reader requires the active run context".into())
    }

    fn schema_json(&self) -> Option<serde_json::Value> {
        Some(context_archive_tool_schema()["function"]["parameters"].clone())
    }

    fn raw_handles(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }
}

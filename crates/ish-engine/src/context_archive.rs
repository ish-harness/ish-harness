use std::collections::HashMap;

use async_trait::async_trait;

use crate::types::ChatMessage;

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
            "description": "Read a page of conversation turns archived by ISH context compaction. Use the exact archive_id from the context compaction anchor.",
            "parameters": {
                "type": "object",
                "properties": {
                    "archive_id": {
                        "type": "string",
                        "description": "The exact context_archive_<sha256> identifier shown in the compaction anchor."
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
    serde_json::to_string(&serde_json::json!({
        "archive_id": key,
        "offset": start,
        "total_messages": messages.len(),
        "messages": &messages[start..end],
        "next_offset": (end < messages.len()).then_some(end),
    }))
    .map_err(|error| format!("ContextArchiveError: failed to encode archive page: {error}"))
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

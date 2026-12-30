use std::collections::HashMap;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::types::{ChatMessage, MessagePart, ToolCall};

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
            "description": "Read a page of what ISH took out of the conversation: turns removed by a compaction, or the whole text of a tool result that was cut. Use the exact archive_id shown there. A page holds about 12,000 characters as it is sent: long text, reasoning and tool-call arguments are cut, and image data is not shown. To go on, pass its next_offset and next_char_offset.",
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
                        "description": "Start this many characters into the first message (its text, then reasoning and tool-call arguments); defaults to 0."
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

/// The most characters the messages of one page take as they are sent: a page must not fill the
/// context that what it reads was taken out of.
const CONTEXT_ARCHIVE_PAGE_CHARS: usize = ish_caps::output_cap::OUTPUT_INLINE_LIMIT;

/// A longer name or id of a message or call is cut: it is no text to page through.
const NAME_CHARS: usize = 256;
/// A longer opaque payload of a reasoning part (a signature, encrypted reasoning) is only named.
const OPAQUE_CHARS: usize = 256;

/// One thing a message holds. `char_offset` counts through the pieces of a message in this order:
/// its text, its reasoning, the JSON of each call's arguments, and one place for each image.
enum Piece<'a> {
    Text(String),
    Reasoning {
        text: &'a str,
        opaque: Option<String>,
    },
    Call {
        call: &'a ToolCall,
        arguments: String,
    },
    Image {
        media_type: &'a str,
        data_chars: usize,
    },
}

impl Piece<'_> {
    fn body(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Reasoning { text, .. } => text,
            Self::Call { arguments, .. } => arguments,
            Self::Image { .. } => "",
        }
    }

    /// How far `char_offset` goes through this piece.
    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.chars().count(),
            _ => self.body().chars().count().max(1),
        }
    }

    /// The piece as a page holds it, with `shown` of its `total` characters from `from`.
    fn render(&self, shown: &str, from: usize, total: usize) -> Value {
        let to = from + shown.chars().count();
        let cut = (from > 0 || to < self.body().chars().count()).then(|| {
            format!(
                "characters {from} to {to} of {total}: the rest is on other pages; to read on pass next_offset and next_char_offset"
            )
        });
        let mut entry = match self {
            Self::Text(_) => json!({"type": "text", "text": shown}),
            Self::Reasoning { opaque, .. } => {
                let mut entry = json!({"type": "reasoning", "text": shown});
                if let Some(opaque) = opaque {
                    entry["omitted"] = json!(opaque);
                }
                entry
            }
            Self::Call { call, .. } => json!({
                "id": short(&call.id),
                "name": short(&call.name),
                "arguments": shown,
            }),
            Self::Image {
                media_type,
                data_chars,
            } => json!({
                "type": "image",
                "media_type": short(media_type),
                "omitted": format!("image data ({data_chars} base64 characters) is not shown"),
            }),
        };
        // Text is told apart by the page's next_offset alone: its pieces join back to the text.
        if let Some(cut) = cut.filter(|_| !matches!(self, Self::Text(_))) {
            entry["cut"] = json!(cut);
        }
        entry
    }
}

fn short(name: &str) -> String {
    match name.char_indices().nth(NAME_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name.to_string(),
    }
}

/// The opaque payloads of a reasoning part that are too long to send, named.
fn opaque_note(payloads: [(&str, Option<usize>); 3]) -> Option<String> {
    let long: Vec<String> = payloads
        .into_iter()
        .filter_map(|(name, chars)| {
            let chars = chars.filter(|chars| *chars > OPAQUE_CHARS)?;
            Some(format!("{name} ({chars} characters)"))
        })
        .collect();
    (!long.is_empty()).then(|| format!("opaque provider data is not shown: {}", long.join(", ")))
}

fn pieces(message: &ChatMessage) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let text = message.text();
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    for part in &message.content {
        if let MessagePart::Reasoning {
            text,
            signature,
            encrypted,
            provider_data,
        } = part
        {
            pieces.push(Piece::Reasoning {
                text: text.as_deref().unwrap_or(""),
                opaque: opaque_note([
                    ("signature", signature.as_ref().map(|s| s.chars().count())),
                    ("encrypted", encrypted.as_ref().map(|s| s.chars().count())),
                    (
                        "provider_data",
                        provider_data
                            .as_ref()
                            .map(|data| data.to_string().chars().count()),
                    ),
                ]),
            });
        }
    }
    for call in message.tool_calls.iter().flatten() {
        pieces.push(Piece::Call {
            call,
            arguments: call.arguments.to_string(),
        });
    }
    for part in &message.content {
        if let MessagePart::Image { media_type, data } = part {
            pieces.push(Piece::Image {
                media_type,
                data_chars: data.len(),
            });
        }
    }
    pieces
}

/// The members of a message that every page of it repeats, with `content` and no calls.
fn frame(message: &ChatMessage, content: Vec<Value>) -> Value {
    let mut frame = json!({"role": short(&message.role), "content": content});
    if let Some(name) = &message.name {
        frame["name"] = json!(short(name));
    }
    if let Some(id) = &message.tool_call_id {
        frame["tool_call_id"] = json!(short(id));
    }
    frame
}

/// The whole message as a page holds it: as it is, but for images and long opaque payloads.
fn whole(message: &ChatMessage) -> Value {
    let pieces = pieces(message);
    let mut named = pieces.iter().filter_map(|piece| match piece {
        Piece::Reasoning { opaque, .. } => Some((opaque.is_some(), piece)),
        _ => None,
    });
    let mut images = pieces
        .iter()
        .filter(|piece| matches!(piece, Piece::Image { .. }));
    let content = message
        .content
        .iter()
        .map(|part| match part {
            MessagePart::Image { .. } => images
                .next()
                .map_or(Value::Null, |image| image.render("", 0, 1)),
            MessagePart::Reasoning { text, .. } => match named.next() {
                Some((true, piece)) => {
                    let text = text.as_deref().unwrap_or("");
                    piece.render(text, 0, text.chars().count())
                }
                _ => json!(part),
            },
            MessagePart::Text { .. } => json!(part),
        })
        .collect();
    let mut whole = frame(message, content);
    if let Some(calls) = &message.tool_calls {
        whole["tool_calls"] = calls
            .iter()
            .map(|call| {
                json!({"id": short(&call.id), "name": short(&call.name), "arguments": call.arguments})
            })
            .collect();
    }
    whole
}

fn sent_chars(value: &Value) -> usize {
    value.to_string().chars().count()
}

/// The longest start of `text` that takes at most `room` characters as a JSON string.
fn fitting(text: &str, room: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            _ => 1,
        };
        if used > room {
            return &text[..at];
        }
    }
    text
}

/// What of `message` fits `room` from `skip` on, and where in it the next page goes on.
fn part_of(message: &ChatMessage, skip: usize, room: usize) -> (Value, Option<usize>) {
    let mut content = Vec::new();
    let mut calls = Vec::new();
    let mut used = sent_chars(&frame(message, Vec::new())) + r#","tool_calls":[]"#.len();
    let mut start = 0;
    let mut next = None;
    for piece in pieces(message) {
        let len = piece.len();
        let end = start + len;
        if end <= skip {
            start = end;
            continue;
        }
        let from = skip.saturating_sub(start);
        let body = piece.body();
        let rest = body
            .char_indices()
            .nth(from)
            .map_or("", |(at, _)| &body[at..]);
        // The entry with nothing of its body, its note at its longest.
        let bare = sent_chars(&piece.render("", len, len)) + 1;
        let left = room.saturating_sub(used + bare);
        let shown = fitting(rest, left);
        let none = if rest.is_empty() {
            used + bare > room
        } else {
            shown.is_empty()
        };
        if none && !(content.is_empty() && calls.is_empty()) {
            next = Some(start + from);
            break;
        }
        let entry = piece.render(shown, from, len);
        used += sent_chars(&entry) + 1;
        match piece {
            Piece::Call { .. } => calls.push(entry),
            _ => content.push(entry),
        }
        if shown.len() < rest.len() {
            next = Some(start + from + shown.chars().count());
            break;
        }
        start = end;
    }
    let mut part = frame(message, content);
    if !calls.is_empty() {
        part["tool_calls"] = Value::Array(calls);
    }
    (part, next)
}

/// The messages of one page, starting `skip` characters into the first; the index the next page
/// starts at, and how many characters into that message when this page ends inside it.
fn text_page(messages: &[ChatMessage], skip: usize) -> (Vec<Value>, usize, Option<usize>) {
    let mut page = Vec::new();
    let mut room = CONTEXT_ARCHIVE_PAGE_CHARS;
    for (index, message) in messages.iter().enumerate() {
        let skip = if index == 0 { skip } else { 0 };
        if skip == 0 {
            let whole = whole(message);
            let sent = sent_chars(&whole);
            if sent <= room {
                room -= sent;
                page.push(whole);
                continue;
            }
            // A message that does not fit starts a page of its own.
            if !page.is_empty() {
                return (page, index, None);
            }
        }
        let (part, next) = part_of(message, skip, room);
        room = room.saturating_sub(sent_chars(&part));
        page.push(part);
        if next.is_some() {
            return (page, index, next);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page of `messages`, read to the end.
    fn pages(messages: &[ChatMessage]) -> Vec<Value> {
        let serialized = serde_json::to_string(messages).unwrap();
        let digest = crate::crypto::hash_sha256(&serde_json::to_vec(messages).unwrap());
        let key = format!("{CONTEXT_ARCHIVE_KEY_PREFIX}{digest}");
        let source_data = HashMap::from([(key.clone(), serialized)]);
        let mut arguments = json!({"archive_id": key});
        let mut pages = Vec::new();
        loop {
            let page = read_context_archive(&arguments, &source_data).unwrap();
            assert!(page.chars().count() < CONTEXT_ARCHIVE_PAGE_CHARS + 500);
            let page: Value = serde_json::from_str(&page).unwrap();
            let next = page["next_offset"].clone();
            let next_char = page["next_char_offset"].clone();
            pages.push(page);
            assert!(pages.len() < 200, "the pages go on");
            if next.is_null() {
                return pages;
            }
            arguments["offset"] = next;
            arguments["char_offset"] = json!(next_char.as_u64().unwrap_or(0));
        }
    }

    /// What `member` of every entry of `list` holds, joined across the pages.
    fn joined(pages: &[Value], list: &str, member: &str) -> String {
        pages
            .iter()
            .flat_map(|page| page["messages"].as_array().unwrap())
            .flat_map(|message| message[list].as_array().into_iter().flatten())
            .filter_map(|entry| entry[member].as_str())
            .collect()
    }

    #[test]
    fn a_large_argument_is_cut_and_read_whole_over_pages() {
        let arguments = json!({"content": "line \"é\"\n".repeat(25_000)});
        assert!(arguments.to_string().len() > 200_000);
        let mut call = ChatMessage::assistant("writing the file");
        call.tool_calls = Some(vec![ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: arguments.clone(),
        }]);
        let pages = pages(&[call, ChatMessage::user("after")]);
        assert!(pages.len() > 16);
        let first = &pages[0]["messages"][0]["tool_calls"][0];
        assert!(first["cut"].as_str().unwrap().contains("next_char_offset"));
        assert_eq!(joined(&pages, "content", "text"), "writing the fileafter");
        assert_eq!(
            joined(&pages, "tool_calls", "arguments"),
            arguments.to_string()
        );
    }

    #[test]
    fn an_image_is_named_not_sent_and_long_reasoning_is_read_over_pages() {
        let data = "iVBORw0K".repeat(20_000);
        let thought = "think ".repeat(5_000);
        let mut message = ChatMessage::user("see this");
        message.content.push(MessagePart::image("image/png", &data));
        let mut reply = ChatMessage::assistant("seen");
        reply.content.push(MessagePart::Reasoning {
            text: Some(thought.clone()),
            signature: Some("s".repeat(30_000)),
            encrypted: None,
            provider_data: None,
        });
        let pages = pages(&[message, reply]);
        let sent: String = pages.iter().map(Value::to_string).collect();
        assert!(!sent.contains("iVBORw0K"));
        assert!(!sent.contains(&"s".repeat(300)));
        let image = &pages[0]["messages"][0]["content"][1];
        assert_eq!(image["media_type"], "image/png");
        assert!(image["omitted"].as_str().unwrap().contains("160000"));
        let text = joined(&pages, "content", "text");
        assert_eq!(text, format!("see thisseen{thought}"));
    }
}

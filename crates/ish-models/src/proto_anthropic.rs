//! Anthropic Messages: request body and streamed reply parser.

use crate::call::FinishReason;
use crate::effort::Thinking;
use crate::proto::{
    parse_arguments, usage_u64, BuildInput, Parsed, StreamFailure, StreamOut, StreamParser, Usage,
};
use crate::types::ToolCall;
use crate::wire::{field, ReasoningPart, WireMessage};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};

fn image_block(media_type: &str, data: &str) -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    let same_role = messages
        .last()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some(role);
    if same_role {
        if let Some(content) = messages
            .last_mut()
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
        {
            content.extend(blocks);
            return;
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

/// The `messages` array. An empty text block is never produced (Anthropic rejects them): empty
/// text is left out, and a message left with no block is left out.
pub(crate) fn messages_json(messages: &[WireMessage]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages.iter().filter(|message| message.role != "system") {
        match message.role.as_str() {
            "tool" => {
                let images: Vec<_> = message.images().collect();
                let content = if images.is_empty() {
                    json!(message.text_content())
                } else {
                    let mut parts: Vec<Value> = message
                        .texts()
                        .map(|text| json!({"type": "text", "text": text}))
                        .collect();
                    for (media_type, data) in images {
                        parts.push(image_block(media_type, data));
                    }
                    Value::Array(parts)
                };
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.as_deref().unwrap_or(""),
                    "content": content,
                });
                push_blocks(&mut out, "user", vec![block]);
            }
            "assistant" => push_blocks(&mut out, "assistant", assistant_blocks(message)),
            _ => {
                let mut blocks: Vec<Value> = message
                    .texts()
                    .map(|text| json!({"type": "text", "text": text}))
                    .collect();
                for (media_type, data) in message.images() {
                    blocks.push(image_block(media_type, data));
                }
                push_blocks(&mut out, "user", blocks);
            }
        }
    }
    out
}

/// Where a thinking block sat in its reply, kept in its part's `provider_data.after` when it was
/// not at the start: the bytes of the reply's text and the number of tool calls before it, and in
/// `splits` where one text block ended and the next began within those bytes.
fn placed(
    mut part: ReasoningPart,
    text: usize,
    tools: usize,
    text_starts: &[usize],
) -> ReasoningPart {
    if (text, tools) != (0, 0) {
        if let Some(data) = part.provider_data.as_mut() {
            data["after"] = json!({"text": text, "tools": tools});
            let splits: Vec<usize> = text_starts
                .iter()
                .copied()
                .filter(|at| *at < text)
                .collect();
            if !splits.is_empty() {
                data["after"]["splits"] = json!(splits);
            }
        }
    }
    part
}

/// The text block boundaries a thinking block recorded before it.
fn splits(part: &ReasoningPart) -> Vec<usize> {
    part.provider_data
        .as_ref()
        .and_then(|data| data.pointer("/after/splits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .map(|at| at as usize)
        .collect()
}

fn placement(part: &ReasoningPart) -> (usize, usize) {
    let after = |key: &str| {
        part.provider_data
            .as_ref()
            .and_then(|data| data.pointer(&format!("/after/{key}")))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    };
    (after("text"), after("tools"))
}

/// An assistant message's blocks. Thinking blocks go back as they came and where they came: the
/// API refuses a tool-use turn whose thinking blocks were changed or moved. A block that was not
/// at the start of its reply carries the text and tool calls that preceded it, and the message is
/// laid out in that order (text before the tool calls of the same stretch, as the API writes
/// them). When the positions do not fit the message's text and tool calls (a stored message that
/// was edited), only the thinking blocks that led their reply go, first; a block that sat further
/// in cannot go back where it was and the API refuses it anywhere else. Text and tool calls follow.
fn assistant_blocks(message: &WireMessage) -> Vec<Value> {
    let thinking: Vec<(&Value, (usize, usize))> = message
        .reasoning()
        .filter(|part| part.field() == Some(field::ANTHROPIC_BLOCK))
        .filter_map(|part| Some((part.value()?, placement(part))))
        .collect();
    let texts: Vec<&str> = message.texts().collect();
    let text_block = |text: &str| json!({"type": "text", "text": text});
    let tool_block = |call: &ToolCall| {
        json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": call.arguments,
        })
    };
    let calls = &message.tool_calls;
    let boundaries: std::collections::BTreeSet<usize> = message
        .reasoning()
        .filter(|part| part.field() == Some(field::ANTHROPIC_BLOCK))
        .flat_map(splits)
        .collect();
    let in_reply_order = || -> Option<Vec<Value>> {
        if texts.len() > 1 || thinking.iter().all(|(_, at)| *at == (0, 0)) {
            return None;
        }
        let text = texts.first().copied().unwrap_or("");
        let mut blocks = Vec::new();
        let (mut text_at, mut tool_at) = (0, 0);
        let mut stretch = |blocks: &mut Vec<Value>, text_to: usize, tool_to: usize| {
            let fits = text_at <= text_to
                && text_to <= text.len()
                && text.is_char_boundary(text_to)
                && tool_at <= tool_to
                && tool_to <= calls.len();
            if !fits {
                return false;
            }
            let mut from = text_at;
            let cuts = boundaries
                .iter()
                .copied()
                .filter(|at| *at > text_at && *at < text_to && text.is_char_boundary(*at));
            for to in cuts.chain([text_to]) {
                let piece = &text[from..to];
                if !piece.trim().is_empty() {
                    blocks.push(text_block(piece));
                }
                from = to;
            }
            blocks.extend(calls[tool_at..tool_to].iter().map(tool_block));
            (text_at, tool_at) = (text_to, tool_to);
            true
        };
        for (block, (text_to, tool_to)) in &thinking {
            if !stretch(&mut blocks, *text_to, *tool_to) {
                return None;
            }
            blocks.push((*block).clone());
        }
        stretch(&mut blocks, text.len(), calls.len()).then_some(blocks)
    };
    if let Some(blocks) = in_reply_order() {
        return blocks;
    }
    let mut blocks: Vec<Value> = thinking
        .iter()
        .filter(|(_, at)| *at == (0, 0))
        .map(|(block, _)| (*block).clone())
        .collect();
    blocks.extend(texts.iter().map(|text| text_block(text)));
    blocks.extend(calls.iter().map(tool_block));
    blocks
}

fn mark_last_block(messages: &mut [Value]) {
    let Some(blocks) = messages
        .last_mut()
        .and_then(|message| message.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    if let Some(block) = blocks.iter_mut().rev().find(|block| !is_thinking(block)) {
        block["cache_control"] = json!({"type": "ephemeral"});
    }
}

fn is_thinking(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

/// What a thinking block is remembered by once the API refused it.
fn thinking_key(block: &Value) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    block.to_string().hash(&mut hasher);
    hasher.finish()
}

/// The `messages.{i}.content.{j}` position an error message names.
fn named_position(error: &str) -> Option<(usize, usize)> {
    let number = |text: &str| -> Option<(usize, usize)> {
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        Some((text[..digits].parse().ok()?, digits))
    };
    error.match_indices("messages.").find_map(|(at, found)| {
        let rest = &error[at + found.len()..];
        let (message, used) = number(rest)?;
        let (block, _) = number(rest[used..].strip_prefix(".content.")?)?;
        Some((message, block))
    })
}

/// The thinking blocks to leave out after the API refused a request because one is bound to a
/// different conversation (the history before it was rewritten, as compaction does): the block
/// the error names and every thinking block after it, or every thinking block when the error
/// names no thinking block of `body`. Text and tool calls stay.
pub(crate) fn unbound_thinking(body: &Value, error: &str) -> Vec<u64> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let blocks_of = |message: &'_ Value| -> Vec<Value> {
        message
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let from = named_position(error).filter(|(message, block)| {
        messages
            .get(*message)
            .is_some_and(|message| blocks_of(message).get(*block).is_some_and(is_thinking))
    });
    let (from_message, from_block) = from.unwrap_or((0, 0));
    let mut keys = Vec::new();
    for (index, message) in messages.iter().enumerate().skip(from_message) {
        let skip = if index == from_message { from_block } else { 0 };
        for block in blocks_of(message).iter().skip(skip) {
            if is_thinking(block) {
                keys.push(thinking_key(block));
            }
        }
    }
    keys
}

/// Feed `value` without its cache breakpoints to `hasher`, in a form that does not depend on the
/// order of an object's keys. A breakpoint moves from request to request and is no part of what
/// the model read.
fn feed(value: &Value, hasher: &mut Sha256) {
    let text = |hasher: &mut Sha256, tag: u8, text: &str| {
        hasher.update([tag]);
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    };
    match value {
        Value::Object(map) => {
            hasher.update(b"{");
            let mut keys: Vec<&String> = map.keys().filter(|key| *key != "cache_control").collect();
            keys.sort();
            for key in keys {
                text(hasher, b'k', key);
                feed(&map[key], hasher);
            }
            hasher.update(b"}");
        }
        Value::Array(items) => {
            hasher.update(b"[");
            // thinking blocks are left out: taking one out must not change what later ones are
            // bound to
            for item in items.iter().filter(|item| !is_thinking(item)) {
                feed(item, hasher);
            }
            hasher.update(b"]");
        }
        Value::String(string) => text(hasher, b's', string),
        scalar => text(hasher, b'v', &scalar.to_string()),
    }
}

/// The first eight bytes of a hash. It is stored with thinking blocks, so it must be the same in
/// every build of ish.
fn short(hasher: Sha256) -> u64 {
    let digest = hasher.finalize();
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

/// What the thinking blocks of each message of `body` are bound to: entry `i` is a hash of
/// `system`, `tools` and the messages before message `i`; the last entry covers the whole request
/// and is what the blocks of its reply are bound to.
pub(crate) fn prefix_hashes(body: &Value) -> Vec<u64> {
    let mut state = {
        let mut hasher = Sha256::new();
        // a system prompt is a string without prompt caching and a list with it: one prefix
        match body.get("system") {
            Some(Value::String(text)) => {
                feed(&json!([{"type": "text", "text": text}]), &mut hasher)
            }
            system => feed(system.unwrap_or(&Value::Null), &mut hasher),
        }
        feed(body.get("tools").unwrap_or(&Value::Null), &mut hasher);
        short(hasher)
    };
    let mut hashes = vec![state];
    for message in body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        // a message of nothing but thinking goes with its blocks when they are stale: it is no
        // part of what a later block is bound to
        let only_thinking = message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(is_thinking));
        if only_thinking {
            hashes.push(state);
            continue;
        }
        let mut hasher = Sha256::new();
        hasher.update(state.to_be_bytes());
        feed(message, &mut hasher);
        state = short(hasher);
        hashes.push(state);
    }
    hashes
}

/// Record with each thinking block of a reply the prefix it was produced after
/// (`provider_data.bound`), so that any model object can tell later whether it still holds.
pub(crate) fn record_binding(reasoning: &mut [ReasoningPart], prefix: u64) {
    for part in reasoning {
        if part.field() == Some(field::ANTHROPIC_BLOCK) {
            if let Some(data) = part.provider_data.as_mut() {
                data["bound"] = json!(format!("{prefix:016x}"));
            }
        }
    }
}

/// The bindings the stored thinking blocks of `messages` carry: block key and prefix.
pub(crate) fn stored_bindings(messages: &[WireMessage]) -> Vec<(u64, u64)> {
    messages
        .iter()
        .flat_map(WireMessage::reasoning)
        .filter_map(|part| {
            let bound = part.provider_data.as_ref()?.get("bound")?.as_str()?;
            Some((
                reply_thinking_key(part)?,
                u64::from_str_radix(bound, 16).ok()?,
            ))
        })
        .collect()
}

/// The key of a thinking block as a reply carries it.
pub(crate) fn reply_thinking_key(part: &ReasoningPart) -> Option<u64> {
    (part.field() == Some(field::ANTHROPIC_BLOCK))
        .then(|| part.value().map(thinking_key))
        .flatten()
}

/// Most prefixes remembered for a model object; beyond it the knowledge is dropped as a whole.
pub(crate) const MAX_BOUND_PREFIXES: usize = 65_536;

/// The prefixes each thinking block was bound to. Blocks of the same content (unsigned
/// thinking) can be bound to several.
#[derive(Debug, Default)]
pub(crate) struct Bindings {
    prefixes: HashMap<u64, HashSet<u64>>,
    total: usize,
}

impl Bindings {
    pub(crate) fn bind(&mut self, key: u64, prefix: u64) {
        if self.get(key).is_some_and(|known| known.contains(&prefix)) {
            return;
        }
        if self.total >= MAX_BOUND_PREFIXES {
            *self = Self::default();
        }
        self.prefixes.entry(key).or_default().insert(prefix);
        self.total += 1;
    }

    fn get(&self, key: u64) -> Option<&HashSet<u64>> {
        self.prefixes.get(&key)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.total
    }
}

/// The thinking blocks of `body` whose history was rewritten since they were produced, by
/// position (message, block). A thinking block is valid only after the `system`, `tools` and
/// messages it was produced after; `bound` holds those prefixes for each block that records one
/// or that this model object sent before. A block bound to other prefixes only is stale; so is a
/// block seen for the first time that follows a stale one, since its history holds the rewrite
/// too. A block bound to the prefix it has now stays: it was produced after the rewrite. Any
/// other block seen for the first time is bound to the prefix it has now.
pub(crate) fn stale_thinking(
    body: &Value,
    hashes: &[u64],
    bound: &mut Bindings,
) -> Vec<(usize, usize)> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut stale = Vec::new();
    // bound after the walk: two blocks of the same content that are both new are both new
    let mut seen = Vec::new();
    for (index, (message, prefix)) in messages.iter().zip(hashes).enumerate() {
        let blocks = message.get("content").and_then(Value::as_array);
        for (at, block) in blocks.into_iter().flatten().enumerate() {
            if !is_thinking(block) {
                continue;
            }
            let key = thinking_key(block);
            match bound.get(key) {
                Some(prefixes) if !prefixes.contains(prefix) => stale.push((index, at)),
                Some(_) => {}
                None if !stale.is_empty() => stale.push((index, at)),
                None => seen.push((key, *prefix)),
            }
        }
    }
    for (key, prefix) in seen {
        bound.bind(key, prefix);
    }
    stale
}

/// Take the blocks at `positions` (message, block; in order) out of a request body, and the
/// messages that leaves empty.
pub(crate) fn remove_thinking_at(body: &mut Value, positions: &[(usize, usize)]) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for &(message, block) in positions.iter().rev() {
        if let Some(blocks) = messages[message]
            .get_mut("content")
            .and_then(Value::as_array_mut)
        {
            blocks.remove(block);
        }
    }
    drop_empty_messages(messages);
}

fn drop_empty_messages(messages: &mut Vec<Value>) {
    messages.retain(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_none_or(|blocks| !blocks.is_empty())
    });
}

/// Whether any message of `body` holds a thinking block.
pub(crate) fn has_thinking(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flatten()
        .any(is_thinking)
}

/// The thinking blocks of `body` not known to be bound to the prefix they have in it, by position
/// (message, block).
pub(crate) fn unproven_thinking(
    body: &Value,
    hashes: &[u64],
    bound: &Bindings,
) -> Vec<(usize, usize)> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut unproven = Vec::new();
    for (index, (message, prefix)) in messages.iter().zip(hashes).enumerate() {
        let blocks = message.get("content").and_then(Value::as_array);
        for (at, block) in blocks.into_iter().flatten().enumerate() {
            let proven = || {
                bound
                    .get(thinking_key(block))
                    .is_some_and(|prefixes| prefixes.contains(prefix))
            };
            if is_thinking(block) && !proven() {
                unproven.push((index, at));
            }
        }
    }
    unproven
}

/// Take the thinking blocks in `dropped` out of a request body; a message left with no block goes
/// too.
pub(crate) fn remove_thinking(body: &mut Value, dropped: &HashSet<u64>) {
    if dropped.is_empty() {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages.iter_mut() {
        if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
            blocks.retain(|block| !(is_thinking(block) && dropped.contains(&thinking_key(block))));
        }
    }
    drop_empty_messages(messages);
}

pub(crate) fn request_body(input: &BuildInput<'_>) -> Result<Value, String> {
    let system = input
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .map(WireMessage::text_content)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut messages = messages_json(input.messages);
    let mut declarations: Vec<Value> = input
        .tools
        .iter()
        .filter_map(|tool| tool.get("function"))
        .map(|function| {
            json!({
                "name": function.get("name"),
                "description": function.get("description").and_then(Value::as_str).unwrap_or(""),
                "input_schema": function.get("parameters").cloned()
                    .map(crate::schema_annotations::strip_provider_annotations)
                    .unwrap_or(json!({"type": "object", "properties": {}})),
            })
        })
        .collect();
    if input.caching {
        // Anthropic's prefix order is tools -> system -> messages: one fixed breakpoint on the
        // system prompt covers both; with no system prompt it goes on the last tool. One more on
        // the last message of the request, which moves forward each turn.
        if system.is_empty() {
            if let Some(last_tool) = declarations.last_mut() {
                last_tool["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        mark_last_block(&mut messages);
    }
    let max_tokens = input
        .reply_limit
        .unwrap_or(crate::reply_limit::ANTHROPIC_DEFAULT_REPLY_LIMIT);
    let mut body = Map::new();
    body.insert("model".into(), json!(input.model));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    if !system.is_empty() {
        body.insert(
            "system".into(),
            if input.caching {
                json!([{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}])
            } else {
                json!(system)
            },
        );
    }
    if !declarations.is_empty() {
        body.insert("tools".into(), Value::Array(declarations));
    }
    let thinking = |mut thinking: Value| {
        if input.send_display {
            thinking["display"] = json!(if input.show_reasoning {
                "summarized"
            } else {
                "omitted"
            });
        }
        thinking
    };
    match input.thinking {
        Thinking::Budget(budget) => {
            // `budget_tokens` must be at least 1,024 and below `max_tokens`: a budget the limit
            // cannot hold is not sent
            let budget = (*budget).min(max_tokens.saturating_sub(1));
            if budget >= crate::effort::ANTHROPIC_MIN_BUDGET {
                body.insert(
                    "thinking".into(),
                    thinking(json!({"type": "enabled", "budget_tokens": budget})),
                );
            }
        }
        Thinking::Adaptive(level) => {
            body.insert("thinking".into(), thinking(json!({"type": "adaptive"})));
            body.insert("output_config".into(), json!({"effort": level}));
        }
        Thinking::Disabled => {
            body.insert("thinking".into(), json!({"type": "disabled"}));
        }
        Thinking::BetweenTools => {
            body.insert("thinking".into(), json!({"type": "between_tools"}));
        }
        Thinking::None
        | Thinking::Skipped { .. }
        | Thinking::Level(_)
        | Thinking::LowestLevel(_) => {}
    }
    if let Some(temperature) = input.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    Ok(Value::Object(body))
}

enum Block {
    Text,
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
    /// The block as it started (every field kept, to be sent back as it came) with the text and
    /// signature its deltas add.
    Thinking {
        block: Value,
        text: String,
        signature: String,
        /// The bytes of reply text and the tool calls that came before the block.
        after: (usize, usize),
    },
    Redacted {
        block: Value,
        after: (usize, usize),
    },
    Other,
}

/// A finished tool block: (id, name, arguments).
type FinishedTool = (String, String, String);

#[derive(Default)]
pub(crate) struct AnthropicStream {
    /// The open blocks by their `index`.
    blocks: BTreeMap<u64, Block>,
    /// Tool blocks in the order they finished: a later block that reuses an index (or leaves it
    /// out) cannot overwrite one.
    tools: Vec<FinishedTool>,
    text: String,
    /// The offsets in `text` at which a further text block began.
    text_starts: Vec<usize>,
    reasoning: Vec<ReasoningPart>,
    usage: Usage,
    finish: Option<FinishReason>,
    terminal: bool,
}

impl AnthropicStream {
    fn take_usage(&mut self, usage: &Value) {
        let get = |key: &str| usage.get(key).and_then(Value::as_u64);
        let input = get("input_tokens");
        let read = get("cache_read_input_tokens");
        let write = get("cache_creation_input_tokens");
        if input.is_some() || read.is_some() || write.is_some() {
            if let Some(read) = read {
                self.usage.cached = read;
            }
            if let Some(write) = write {
                self.usage.cache_write = write;
            }
            if let Some(input) = input {
                // The reported prompt count is every input token: uncached + read + written.
                self.usage.prompt = input;
            }
            self.usage.reported = true;
        }
        if let Some(output) = get("output_tokens") {
            self.usage.completion = output;
        }
        // thinking is part of `output_tokens`, reported apart in the closing usage
        if let Some(thinking) = usage_u64(usage, "/output_tokens_details/thinking_tokens") {
            self.usage.reasoning = thinking;
        }
    }

    fn finish_block(&mut self, index: u64) {
        match self.blocks.remove(&index) {
            Some(Block::Thinking {
                mut block,
                text,
                signature,
                after,
            }) => {
                block["thinking"] = json!(text);
                if !signature.is_empty() {
                    block["signature"] = json!(signature);
                }
                let mut part = ReasoningPart::with_field(field::ANTHROPIC_BLOCK, block);
                part.text = Some(text);
                if !signature.is_empty() {
                    part.signature = Some(signature);
                }
                self.reasoning
                    .push(placed(part, after.0, after.1, &self.text_starts));
            }
            Some(Block::Redacted { block, after }) => {
                let part = ReasoningPart::with_field(field::ANTHROPIC_BLOCK, block);
                self.reasoning
                    .push(placed(part, after.0, after.1, &self.text_starts));
            }
            Some(Block::Tool {
                id,
                name,
                arguments,
            }) => self.tools.push((id, name, arguments)),
            Some(Block::Text | Block::Other) | None => {}
        }
    }
}

impl StreamParser for AnthropicStream {
    fn event(
        &mut self,
        name: &str,
        data: &Value,
        out: &mut StreamOut,
    ) -> Result<(), StreamFailure> {
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or(name);
        let index = data.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind {
            "message_start" => {
                if let Some(usage) = data.pointer("/message/usage") {
                    self.take_usage(usage);
                }
            }
            "content_block_start" => {
                // a block that starts at an index still open ends the earlier one there
                self.finish_block(index);
                let block = data.get("content_block").cloned().unwrap_or_default();
                let open_tools = self
                    .blocks
                    .values()
                    .filter(|block| matches!(block, Block::Tool { .. }))
                    .count();
                let after = (self.text.len(), self.tools.len() + open_tools);
                let entry = match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if !self.text.is_empty() {
                            self.text_starts.push(self.text.len());
                        }
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                self.text.push_str(text);
                                out.text.push(text.to_string());
                            }
                        }
                        Block::Text
                    }
                    Some("tool_use") => Block::Tool {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        arguments: String::new(),
                    },
                    Some("thinking") => Block::Thinking {
                        block: block.clone(),
                        text: block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        signature: block
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        after,
                    },
                    Some("redacted_thinking") => Block::Redacted { block, after },
                    _ => Block::Other,
                };
                self.blocks.insert(index, entry);
            }
            "content_block_delta" => {
                let delta = data.get("delta").cloned().unwrap_or_default();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.text.push_str(text);
                            out.text.push(text.to_string());
                        }
                    }
                    Some("input_json_delta") => {
                        if let (Some(partial), Some(Block::Tool { arguments, .. })) = (
                            delta.get("partial_json").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            arguments.push_str(partial);
                        }
                    }
                    Some("thinking_delta") => {
                        if let (Some(text), Some(Block::Thinking { text: acc, .. })) = (
                            delta.get("thinking").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            acc.push_str(text);
                            out.reasoning.push(text.to_string());
                        }
                    }
                    Some("signature_delta") => {
                        if let (Some(sig), Some(Block::Thinking { signature, .. })) = (
                            delta.get("signature").and_then(Value::as_str),
                            self.blocks.get_mut(&index),
                        ) {
                            signature.push_str(sig);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => self.finish_block(index),
            "message_delta" => {
                if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish = Some(match reason {
                        "end_turn" | "stop_sequence" => FinishReason::Stop,
                        // cut at the context window: the reply is as incomplete as at max_tokens
                        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
                        "tool_use" => FinishReason::ToolCalls,
                        "refusal" => FinishReason::Refusal,
                        other => FinishReason::Other(other.to_string()),
                    });
                }
                if let Some(usage) = data.get("usage") {
                    self.take_usage(usage);
                }
            }
            "message_stop" => self.terminal = true,
            "error" => {
                let error_type = data
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let message = data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the provider reported an error");
                return Err(crate::proto::stream_error(
                    format!("Provider stream error: {error_type}: {message}"),
                    &[data.pointer("/error/type"), data.pointer("/error/code")],
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn terminal(&self) -> bool {
        self.terminal
    }

    fn usage(&self) -> Usage {
        self.finalized_usage()
    }

    fn finish(mut self: Box<Self>) -> Parsed {
        // tool blocks still open when the reply ended are kept, in index order (an open thinking
        // block is not: its signature may be incomplete)
        let open = std::mem::take(&mut self.blocks);
        for block in open.into_values() {
            if let Block::Tool {
                id,
                name,
                arguments,
            } = block
            {
                self.tools.push((id, name, arguments));
            }
        }
        let usage = self.finalized_usage();
        let mut parsed = Parsed {
            text: self.text,
            reasoning: self.reasoning,
            usage,
            finish: self.finish,
            ..Parsed::default()
        };
        for (id, name, arguments) in self.tools {
            match parse_arguments(&id, &name, &arguments) {
                Ok(arguments) => parsed.tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                }),
                Err(malformed) => parsed.malformed.push(malformed),
            }
        }
        parsed
    }
}

impl AnthropicStream {
    /// Anthropic reports uncached, cache-read and cache-creation input tokens separately; the
    /// common prompt count is their sum.
    fn finalized_usage(&self) -> Usage {
        let mut usage = self.usage;
        usage.prompt = self
            .usage
            .prompt
            .saturating_add(self.usage.cached)
            .saturating_add(self.usage.cache_write);
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(events: &[Value]) -> Parsed {
        let mut parser = Box::<AnthropicStream>::default();
        for data in events {
            let mut out = StreamOut::default();
            parser.event("", data, &mut out).unwrap();
        }
        parser.finish()
    }

    fn tool(index: Option<u64>, id: &str, arguments: &str) -> Vec<Value> {
        let mut start = json!({"type":"content_block_start","content_block":{"type":"tool_use","id":id,"name":"read","input":{}}});
        let mut delta = json!({"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":arguments}});
        let mut stop = json!({"type":"content_block_stop"});
        if let Some(index) = index {
            for event in [&mut start, &mut delta, &mut stop] {
                event["index"] = json!(index);
            }
        }
        vec![start, delta, stop]
    }

    fn body_with(thinking: &Thinking, reply_limit: Option<u32>) -> Value {
        request_body(&BuildInput {
            model: "claude-haiku-4-5",
            messages: &[],
            tools: &[],
            schema: None,
            temperature: None,
            reply_limit,
            effort: None,
            thinking,
            preserve_thinking: false,
            show_reasoning: true,
            send_display: true,
            store: false,
            caching: false,
            use_max_tokens_field: false,
            include_usage: false,
            include_encrypted_reasoning: false,
            parallel_tool_calls: false,
            extra_body: None,
        })
        .unwrap()
    }

    #[test]
    fn the_remembered_prefixes_are_bounded() {
        let mut bound = Bindings::default();
        for prefix in 0..MAX_BOUND_PREFIXES as u64 + 10 {
            bound.bind(prefix % 2, prefix);
        }
        assert!(bound.len() <= MAX_BOUND_PREFIXES, "{}", bound.len());
    }

    #[test]
    fn the_two_shapes_of_a_system_prompt_hash_alike() {
        let body = |system: Value| json!({"system": system, "messages": []});
        assert_eq!(
            prefix_hashes(&body(json!("rules"))),
            prefix_hashes(&body(json!([
                {"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}
            ])))
        );
    }

    #[test]
    fn a_thinking_block_is_bound_to_what_came_before_it_without_cache_breakpoints() {
        let thinking = json!({"type":"thinking","thinking":"","signature":"S"});
        let body = |first: &str, breakpoint: bool| {
            let mut text = json!({"type":"text","text":first});
            if breakpoint {
                text["cache_control"] = json!({"type":"ephemeral"});
            }
            json!({
                "system": "be brief",
                "tools": [{"name":"read"}],
                "messages": [
                    {"role":"user","content":[text]},
                    {"role":"assistant","content":[thinking.clone(), {"type":"text","text":"ok"}]},
                    {"role":"user","content":[{"type":"text","text":"next"}]},
                ],
            })
        };
        // a cache breakpoint that moved is not a change; another first message is
        assert_eq!(
            prefix_hashes(&body("go", false)),
            prefix_hashes(&body("go", true))
        );
        let (same, other) = (
            prefix_hashes(&body("go", false)),
            prefix_hashes(&body("summary", false)),
        );
        assert_eq!(same.len(), 4);
        assert_eq!(same[0], other[0]);
        assert!(same[1..].iter().zip(&other[1..]).all(|(a, b)| a != b));
        // thinking blocks are no part of what a later block is bound to
        let mut bare = body("go", false);
        bare["messages"][1]["content"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        assert_eq!(prefix_hashes(&bare), prefix_hashes(&body("go", false)));
        // other tools or another system prompt change every prefix
        let mut retooled = body("go", false);
        retooled["tools"] = json!([]);
        assert_ne!(prefix_hashes(&retooled)[0], same[0]);

        let mut bound = Bindings::default();
        // first sight binds, the same history keeps, a rewritten one makes the block stale
        assert!(stale_thinking(
            &body("go", false),
            &prefix_hashes(&body("go", false)),
            &mut bound
        )
        .is_empty());
        assert!(stale_thinking(
            &body("go", true),
            &prefix_hashes(&body("go", true)),
            &mut bound
        )
        .is_empty());
        assert_eq!(
            stale_thinking(
                &body("summary", false),
                &prefix_hashes(&body("summary", false)),
                &mut bound
            ),
            vec![(1, 0)]
        );
        // a summary request keeps the block whose prefix is recorded and binds nothing
        let same_history = body("go", true);
        assert!(unproven_thinking(&same_history, &prefix_hashes(&same_history), &bound).is_empty());
        let other = body("summary", false);
        assert_eq!(
            unproven_thinking(&other, &prefix_hashes(&other), &bound),
            vec![(1, 0)]
        );
        // a block nothing is known of goes, with the message it leaves empty
        let mut request = json!({"messages":[
            {"role":"assistant","content":[thinking.clone()]},
            {"role":"assistant","content":[thinking.clone(), {"type":"text","text":"ok"}]},
        ]});
        let unknown = unproven_thinking(&request, &prefix_hashes(&request), &Bindings::default());
        remove_thinking_at(&mut request, &unknown);
        assert_eq!(
            request["messages"],
            json!([{"role":"assistant","content":[{"type":"text","text":"ok"}]}])
        );
    }

    #[test]
    fn a_budget_is_sent_below_max_tokens_or_not_at_all() {
        // a budget the limit holds goes as it is
        let body = body_with(&Thinking::Budget(4_096), Some(8_000));
        assert_eq!(
            body["thinking"],
            json!({"type":"enabled","budget_tokens":4_096,"display":"summarized"})
        );
        // equal to or above max_tokens: one below it
        for budget in [8_000, 32_768] {
            let body = body_with(&Thinking::Budget(budget), Some(8_000));
            assert_eq!(body["max_tokens"], json!(8_000));
            assert_eq!(
                body["thinking"],
                json!({"type":"enabled","budget_tokens":7_999,"display":"summarized"})
            );
        }
        // the default limit of 8,192 bounds it too
        let body = body_with(&Thinking::Budget(32_768), None);
        assert_eq!(body["thinking"]["budget_tokens"], json!(8_191));
        // a limit that cannot hold the smallest budget: no thinking
        for limit in [1, 1_024] {
            let body = body_with(&Thinking::Budget(4_096), Some(limit));
            assert!(body.get("thinking").is_none(), "{body}");
        }
    }

    #[test]
    fn a_tool_block_that_reuses_an_index_does_not_overwrite_a_finished_one() {
        for index in [None, Some(3)] {
            let mut events = tool(index, "a", "{\"x\":\"1\"}");
            events.extend(tool(index, "b", "{\"x\":\"2\"}"));
            events.push(json!({"type":"message_stop"}));
            let parsed = feed(&events);
            let ids: Vec<_> = parsed
                .tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect();
            assert_eq!(ids, ["a", "b"], "{index:?}");
            assert_eq!(parsed.tool_calls[1].arguments, json!({"x":"2"}));
        }
    }

    #[test]
    fn a_reply_cut_at_the_context_window_is_a_length_finish() {
        let parsed = feed(&[
            json!({"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}),
            json!({"type":"message_stop"}),
        ]);
        assert_eq!(parsed.finish, Some(FinishReason::Length));
    }

    #[test]
    fn a_thinking_block_goes_back_with_every_field_it_came_with() {
        let parsed = feed(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":"","future_field":{"k":1}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"SIG"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ]);
        assert_eq!(
            parsed.reasoning[0].value(),
            Some(
                &json!({"type":"thinking","thinking":"hm","signature":"SIG","future_field":{"k":1}})
            )
        );
    }
}

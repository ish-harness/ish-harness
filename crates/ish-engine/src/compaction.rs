//! Context compaction.
//!
//! When the next request would come within the margin of no longer fitting,
//! the history is replaced by one new prefix: the system prompt, the original
//! task verbatim, a model-written summary of the earlier turns and the latest
//! turns kept verbatim. The full earlier conversation stays in an archive the
//! model can page through. A summary the model cannot write (empty, cut off,
//! overflowing) falls back to a deterministic compaction with no model call.
//!
//! The functions here are pure apart from the [`Summarizer`] they are given.

pub use super::context_archive::{
    context_archive_tool_schema, is_context_archive_key, read_context_archive, ContextArchiveTool,
    CONTEXT_ARCHIVE_TOOL_NAME,
};

use crate::counting::{
    message_text_bytes, message_upper_bound, messages_upper_bound, Entry, Framing, Layout,
    TokenLedger,
};
use crate::types::{ChatMessage, MessagePart, ModelUsage, Warning};
use crate::window::{self, WindowParams};
use async_trait::async_trait;

/// Section order of the summary template.
pub const SUMMARY_SECTIONS: [&str; 7] = [
    "Task",
    "Decisions",
    "Files touched (exact paths)",
    "Commands run and their outcomes",
    "Errors (exact text)",
    "Open items",
    "Next step",
];

/// Inline limits of the output cap's head-and-tail rule, reused to cut a
/// message that is too large for a chunk.
pub const CAP_CHARS: usize = 12_000;
pub const CAP_HEAD_CHARS: usize = 4_000;
pub const CAP_TAIL_CHARS: usize = 8_000;

/// The instruction appended to the conversation for a summary call.
pub fn summary_instruction(text_budget_tokens: i64) -> String {
    let mut s = String::from(
        "Summarise the conversation so far so that work can continue from your summary alone. \
Reply with the summary text only and call no tool. \
Use exactly these sections, in this order, as Markdown headings:\n",
    );
    for (i, section) in SUMMARY_SECTIONS.iter().enumerate() {
        s.push_str(&format!("{}. {section}\n", i + 1));
    }
    s.push_str(&format!(
        "Keep paths, symbols, commands and error messages verbatim. Be concise: at most about {text_budget_tokens} tokens. \
Do not call tools. Reply with the summary only."
    ));
    s
}

/// Instruction for the call that joins chunk summaries.
pub fn join_instruction(text_budget_tokens: i64) -> String {
    format!(
        "Above are summaries of consecutive parts of one conversation. Merge them into one summary \
with the same sections, keeping paths, symbols, commands and error messages verbatim, in at most \
about {text_budget_tokens} tokens. Do not call tools. Reply with the merged summary only."
    )
}

/// What a user who asked for the compaction wants of the summary, as it is added to the
/// instruction of each summary call. The same length in every call.
fn wishes(request: Option<&str>) -> String {
    match request.map(str::trim).filter(|wishes| !wishes.is_empty()) {
        Some(wishes) => format!("\nThe user asks this of the summary:\n{wishes}"),
        None => String::new(),
    }
}

/// `text` cut to `head` + marker + `tail` characters when it exceeds `max`.
pub fn head_tail_chars(text: &str, max: usize, head: usize, tail: usize, note: &str) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let omitted = total - head - tail;
    let head_s: String = text.chars().take(head).collect();
    let tail_s: String = text.chars().skip(total - tail).collect();
    format!("{head_s}\n[… {omitted} characters omitted; {note}]\n{tail_s}")
}

/// `text` trimmed head and tail to at most `max_bytes` UTF-8 bytes (at
/// character boundaries), keeping both ends.
pub fn trim_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = "\n[… trimmed …]\n";
    if max_bytes <= marker.len() + 8 {
        let mut end = max_bytes.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let keep = max_bytes - marker.len();
    let head_len = keep / 3;
    let tail_len = keep - head_len;
    let mut head_end = head_len;
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - tail_len;
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

// ---------------------------------------------------------------------------
// Model side

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryRole {
    /// One call reusing the conversation's own prefix.
    Single,
    /// Chunk `n` of `of` (older turns summarised in parts).
    Chunk { n: usize, of: usize },
    /// The call that joins chunk summaries.
    Join,
}

/// One summary call the engine asks the model layer to make.
#[derive(Debug, Clone)]
pub struct SummaryCall {
    pub role: SummaryRole,
    /// The whole request: system prompt, history or transcript, instruction.
    pub messages: Vec<ChatMessage>,
    /// `S`: the summary text budget in tokens.
    pub text_budget: i64,
    /// `b`: thinking budget in tokens (0 = none).
    pub thinking_budget: i64,
    /// `Rs = S + b`: the reply limit sent, exempt from A.1's clamp (and already bounded by
    /// `W - C` of this request when the window is known).
    pub limit: i64,
    /// `W`: the context window the request was sized for (`None`: unknown).
    pub window: Option<i64>,
    /// `C`: an upper bound of this request's prompt (its bytes), so the model layer bounds the
    /// reply by `W - C` as the engine did.
    pub prompt_tokens: i64,
}

/// The fewest bytes of transcript a chunk must hold: below this a chunked summary costs more
/// calls than it saves, and the compaction is deterministic instead.
pub(crate) const MIN_CHUNK_BYTES: i64 = 2_048;
/// The most chunks one compaction summarises; a transcript that needs more is compacted
/// deterministically (no summary calls are spent on it).
pub(crate) const MAX_CHUNKS: usize = 16;
/// The smallest text budget of a chunk's summary, in tokens.
const MIN_PART_TOKENS: i64 = 512;

#[derive(Debug, Clone, PartialEq)]
pub enum SummaryFailure {
    /// No summary text (empty reply or reasoning only).
    Empty,
    /// Cut off by its limit.
    CutOff,
    /// The compaction request itself overflowed the window.
    Overflow,
    /// A provider failure that is not a window problem.
    Error(crate::models::ModelError),
}

#[derive(Debug, Clone)]
pub struct SummaryReply {
    pub text: Result<String, SummaryFailure>,
    /// Usage of the call (with its own cache-read and cache-write tokens).
    pub usage: Option<ModelUsage>,
    /// Attempts of the call that failed and were billed (retries, broken streams), also when the
    /// call itself failed in the end.
    pub failed_attempts: Vec<crate::models::AttemptUsage>,
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize(&self, call: SummaryCall) -> SummaryReply;
}

// ---------------------------------------------------------------------------
// Planning

pub struct CompactionInput<'a> {
    pub history: &'a [ChatMessage],
    pub layout: Layout,
    pub window: WindowParams,
    pub ceiling_active: bool,
    /// `T`; `None` when there is no trigger (unknown window and no ceiling,
    /// overflow recovery only).
    pub trigger: Option<i64>,
    /// The failed request's `C` when compacting after an overflow error.
    pub failed_count: Option<i64>,
    /// `C` of the history as it stands (last reported + additions).
    pub current_count: i64,
    /// Serialized tool schemas' bytes (they ride in every summary request).
    pub tools_bytes: i64,
    /// Thinking budget for the summary call (0 when none).
    pub thinking_budget: i64,
    /// Skip the model call: go straight to the deterministic compaction.
    pub deterministic_only: bool,
    /// The user asked for this compaction, with these wishes for the summary (which may be
    /// empty). The history then has room left: it is replaced only by a summary, never by a mere
    /// pointer to the archive, and at most a quarter of it is kept verbatim.
    pub request: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionKind {
    Summary,
    Chunked,
    Deterministic,
}

#[derive(Debug)]
pub struct CompactionOutcome {
    pub history: Vec<ChatMessage>,
    pub layout: Layout,
    pub kind: CompactionKind,
    /// `(source_data key, serialized messages)` of the full archive.
    pub archive: Option<(String, String)>,
    /// The first request's `C` after the compaction (upper bound).
    pub first_request_count: i64,
    /// The kept turns as the ledger records them.
    pub kept_entries: Vec<Entry>,
    pub usages: Vec<ModelUsage>,
    pub warnings: Vec<Warning>,
    pub removed_messages: usize,
    pub kept_messages: usize,
    pub summary_calls: usize,
}

#[derive(Debug, PartialEq)]
pub enum CompactionError {
    /// The mandatory part cannot fit: the run ends `context_overflow`.
    ContextOverflow(String),
    /// A provider failure from the summary call.
    Model(crate::models::ModelError),
    /// A compaction the user asked for got no usable summary: the history stays as it is.
    NoSummary(String),
}

fn render_message(m: &ChatMessage, image_path: Option<&str>) -> String {
    let mut s = String::new();
    let role = m.name.as_deref().filter(|_| m.role == "tool");
    match role {
        Some(name) => s.push_str(&format!("[tool result: {name}]\n")),
        None => s.push_str(&format!("[{}]\n", m.role)),
    }
    let c = m.text();
    if !c.is_empty() {
        s.push_str(&c);
        s.push('\n');
    }
    for part in &m.content {
        if let MessagePart::Image { media_type, .. } = part {
            let file = image_path.map_or(String::new(), |path| format!(", file {path}"));
            s.push_str(&format!("[image: {media_type}{file}]\n"));
        }
    }
    for call in m.tool_calls.iter().flatten() {
        s.push_str(&format!(
            "[tool call: {}({})]\n",
            call.name,
            serde_json::to_string(&call.arguments).unwrap_or_default()
        ));
    }
    s
}

/// One message cut to fit `room_bytes` of transcript: first by the output
/// cap's head-and-tail rule, then trimmed in UTF-8 bytes.
fn fit_rendered(rendered: &str, room_bytes: usize) -> String {
    let capped = head_tail_chars(
        rendered,
        CAP_CHARS,
        CAP_HEAD_CHARS,
        CAP_TAIL_CHARS,
        "the full text is in the archive",
    );
    trim_to_bytes(&capped, room_bytes)
}

/// Split transcript pieces into chunks so every chunk request's count
/// (`base` + framing + the chunk's bytes) stays within `capacity`.
pub fn plan_chunks(pieces: &[String], base: i64, capacity: i64, framing: &Framing) -> Vec<String> {
    let room = (capacity - base - framing.per_message * 2).max(256) as usize;
    let mut chunks = Vec::new();
    let mut current = String::new();
    for piece in pieces {
        let piece = if piece.len() > room {
            fit_rendered(piece, room)
        } else {
            piece.clone()
        };
        if !current.is_empty() && current.len() + piece.len() > room {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(&piece);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// The id of the archive of `messages`: the hash of its text, so an archive with a known key is not
/// stored again.
fn archive_id(messages: &[ChatMessage]) -> String {
    let bytes = serde_json::to_vec(messages).unwrap_or_default();
    crate::crypto::hash_sha256(&bytes)
}

/// The file of each message's image, when known.
fn image_paths(messages: &[ChatMessage]) -> Vec<Option<String>> {
    crate::models::images::image_paths(
        messages,
        |message| message.tool_calls.as_deref().unwrap_or_default(),
        |message| message.tool_call_id.as_deref(),
        |message| crate::counting::message_image_count(message) as usize,
    )
}

/// Images the new prefix keeps after a compaction.
pub const KEPT_IMAGES: usize = 10;

/// Replace every image but the latest `keep` with a text note: images are never
/// replaced between compactions, only by one.
fn keep_latest_images(messages: &mut [ChatMessage], keep: usize) {
    let mut seen = 0usize;
    let paths = image_paths(messages);
    for (message, path) in messages.iter_mut().zip(paths).rev() {
        for part in message.content.iter_mut().rev() {
            if let MessagePart::Image { media_type, data } = part {
                seen += 1;
                if seen > keep {
                    *part = MessagePart::text(format!(
                        "[image removed by compaction: {}]",
                        crate::models::images::describe_image(media_type, data, path.as_deref())
                    ));
                }
            }
        }
    }
}

fn first_kept_is_valid(m: &ChatMessage) -> bool {
    m.role != "tool"
}

/// The bytes a kept tool result is cut to at least; a turn that needs less is not kept.
const MIN_CUT_RESULT_BYTES: usize = 1_024;

/// The latest turns a compaction keeps.
struct KeptTurns {
    /// Index into the turns of the first kept one.
    first: usize,
    entries: Vec<Entry>,
    /// Messages (by index in the history) whose text is cut to so many bytes, in order.
    cuts: Vec<(usize, usize)>,
}

/// Choose the latest turns whose recorded counts (plus the framing margin) fit
/// `budget`, cutting only at turn boundaries. A turn whose tool results alone make
/// it larger than the whole budget is kept with those results cut to fit `cut_budget`.
fn choose_kept(
    turns: &[(usize, usize, i64)],
    history: &[ChatMessage],
    budget: i64,
    cut_budget: i64,
    framing: &Framing,
) -> KeptTurns {
    let margin = framing.per_message;
    let mut used = 0;
    let mut first = turns.len();
    let mut entries = Vec::new();
    let mut cuts = Vec::new();
    for (i, &(start, end, tokens)) in turns.iter().enumerate().rev() {
        let mut entry = Entry {
            messages: end - start,
            tokens,
            bounded: false,
        };
        let room = budget - used - margin;
        if tokens > room {
            // A turn that fits the budget by itself is kept whole or not at all.
            if tokens + margin <= budget {
                break;
            }
            let Some((limit, bound)) =
                result_limit(&history[start..end], room.min(cut_budget), framing)
            else {
                break;
            };
            entry.tokens = bound;
            entry.bounded = true;
            cuts.extend(
                (start..end)
                    .filter(|m| result_bytes(&history[*m]) > limit)
                    .map(|m| (m, limit)),
            );
        }
        used += entry.tokens + margin;
        entries.push(entry);
        if first_kept_is_valid(&history[start]) {
            first = i;
        }
    }
    // never start on a tool result
    while first < turns.len() && !first_kept_is_valid(&history[turns[first].0]) {
        first += 1;
    }
    entries.reverse();
    entries.drain(..entries.len() - (turns.len() - first));
    cuts.sort_unstable();
    cuts.retain(|(m, _)| turns.get(first).is_some_and(|turn| *m >= turn.0));
    KeptTurns {
        first,
        entries,
        cuts,
    }
}

/// The bytes of a tool result's text, 0 for any other message.
fn result_bytes(message: &ChatMessage) -> usize {
    if message.role != "tool" {
        return 0;
    }
    message
        .content
        .iter()
        .map(|part| match part {
            MessagePart::Text { text } => text.len(),
            _ => 0,
        })
        .sum()
}

/// The most bytes each tool result of `turn` can keep so that the turn's byte bound is at most
/// `room`, and that bound. `None` when it takes less than [`MIN_CUT_RESULT_BYTES`].
fn result_limit(turn: &[ChatMessage], room: i64, framing: &Framing) -> Option<(usize, i64)> {
    let results: Vec<usize> = turn.iter().map(result_bytes).collect();
    let rest = messages_upper_bound(turn, framing) - results.iter().sum::<usize>() as i64;
    let bound = |limit: usize| {
        rest + results
            .iter()
            .map(|bytes| *bytes.min(&limit) as i64)
            .sum::<i64>()
    };
    let (mut low, mut high) = (MIN_CUT_RESULT_BYTES, CAP_CHARS);
    if bound(low) > room {
        return None;
    }
    while low < high {
        let middle = (low + high).div_ceil(2);
        if bound(middle) <= room {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    Some((low, bound(low)))
}

/// `message` with its text cut head and tail to at most `limit` bytes; the marker says where the
/// full text is: message `offset` of the archive `key`.
fn cut_result(message: &ChatMessage, limit: usize, key: &str, offset: usize) -> ChatMessage {
    let text = message.text();
    let marker = |omitted: usize| {
        format!(
            "\n[… {omitted} characters omitted by compaction; for the full text call `{CONTEXT_ARCHIVE_TOOL_NAME}` with `archive_id` set to `$SOURCE_DATA:{key}`, `offset` {offset} and `char_offset` to start further on]\n"
        )
    };
    let total = text.chars().count();
    let keep = limit.saturating_sub(marker(total).len());
    let mut head = keep / 3;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (keep - keep / 3);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let omitted = text[head..tail].chars().count();
    let cut = format!("{}{}{}", &text[..head], marker(omitted), &text[tail..]);
    let mut message = message.clone();
    message
        .content
        .retain(|part| !matches!(part, MessagePart::Text { .. }));
    message.content.insert(0, MessagePart::text(cut));
    message
}

const SUMMARY_HEAD: &str = "[Summary of earlier work]\n";
const POINTER_HEAD: &str = "[Earlier turns were removed to fit the context window";

/// The `name` of the message a compaction puts in place of the turns it removed: it is known by
/// this mark, not by its text, which a user can paste. No provider is sent it.
const COMPACTION_MESSAGE_NAME: &str = "ish_compaction";

/// Whether a message is what a compaction put in place of the turns it removed.
pub(crate) fn is_compaction_message(message: &ChatMessage) -> bool {
    message.role == "user" && message.name.as_deref() == Some(COMPACTION_MESSAGE_NAME)
}

fn compaction_message(body: String) -> ChatMessage {
    ChatMessage {
        name: Some(COMPACTION_MESSAGE_NAME.into()),
        ..ChatMessage::user(body)
    }
}

/// The last message of the user in `history`, a compaction's own message aside.
pub(crate) fn last_user_message(history: &[ChatMessage]) -> Option<usize> {
    history
        .iter()
        .rposition(|message| message.role == "user" && !is_compaction_message(message))
}

fn summary_message(text: &str, archive_key: Option<&str>, removed: usize) -> ChatMessage {
    let mut body = format!("{SUMMARY_HEAD}{}", text.trim());
    if let Some(key) = archive_key {
        body.push_str(&format!(
            "\n\n[{removed} earlier messages are archived under `$SOURCE_DATA:{key}`; to read them call `{CONTEXT_ARCHIVE_TOOL_NAME}` with `archive_id` set to that handle and page with `offset`.]"
        ));
    }
    compaction_message(body)
}

fn pointer_message(archive_key: Option<&str>, removed: usize) -> ChatMessage {
    let mut body = String::from(POINTER_HEAD);
    if let Some(key) = archive_key {
        body.push_str(&format!(
            "; {removed} messages are archived under `$SOURCE_DATA:{key}`. To read them call `{CONTEXT_ARCHIVE_TOOL_NAME}` with `archive_id` set to that handle and page with `offset`"
        ));
    }
    body.push_str(".]");
    compaction_message(body)
}

/// Compact the history. See the module docs for the shape of the result.
pub async fn compact(
    input: CompactionInput<'_>,
    ledger: &TokenLedger,
    summarizer: &dyn Summarizer,
) -> Result<CompactionOutcome, CompactionError> {
    let framing = *ledger.framing();
    let history = input.history;
    let layout = input.layout;
    if layout.system_len > history.len() || layout.task_index >= history.len() {
        return Err(CompactionError::ContextOverflow(
            "the history holds no task to keep".into(),
        ));
    }
    let system: Vec<ChatMessage> = history[..layout.system_len].to_vec();
    let task = history[layout.task_index].clone();
    // P counts the tool schemas too (the request carries them); a ledger without a count
    // yet (the first request failed) adds their bytes to the system prompt and the task.
    let p = ledger.mandatory().unwrap_or_else(|| {
        messages_upper_bound(&system, &framing)
            + message_upper_bound(&task, &framing)
            + input.tools_bytes.max(0)
    });
    let mut warnings = Vec::new();

    // Turns after the task, as recorded; a tail the ledger has not seen yet
    // (the reply and tool results of the turn that reached the trigger) is one
    // more turn counted by bytes.
    let mut turns: Vec<(usize, usize, i64)> = ledger
        .ranges(layout)
        .into_iter()
        .filter(|(start, _, _)| *start > layout.task_index && *start < history.len())
        .map(|(start, end, tokens)| (start, end.min(history.len()), tokens))
        .collect();
    let covered = turns.last().map_or(layout.task_index + 1, |t| t.1);
    if covered < history.len() {
        let tail = &history[covered..];
        turns.push((covered, history.len(), messages_upper_bound(tail, &framing)));
    }

    // T (or the failed request's count standing in for it).
    let t = input
        .trigger
        .or(input.failed_count)
        .unwrap_or(input.current_count);
    let (reserve, _margin) = input
        .window
        .reserve_and_margin(input.ceiling_active)
        .unwrap_or((0, 0));
    let sizes = window::summary_sizes(
        t,
        p,
        input.thinking_budget,
        input.window.window.map(|w| w - input.current_count),
    );

    let mut usages = Vec::new();
    let mut summary_calls = 0usize;
    let mut kind = CompactionKind::Summary;
    let mut summary_text: Option<String> = None;

    let wishes = wishes(input.request);
    let mut failed: Option<SummaryFailure> = None;
    if !input.deterministic_only {
        let instruction = summary_instruction(sizes.text) + &wishes;
        let instruction_tokens = instruction.len() as i64 + framing.per_message;
        // With no known window, a request that overflowed bounds it: the summary request after
        // it must be smaller than the request that was refused.
        let window_bound = input.window.window.or(input.failed_count);
        let capacity =
            window_bound.map(|w| w - window::compaction_request_reserve(reserve, sizes.limit));
        let request_count = input.current_count + instruction_tokens;
        let fits = capacity.is_none_or(|cap| request_count < cap);
        let mut failure: Option<SummaryFailure> = None;
        if fits {
            let mut messages = history.to_vec();
            messages.push(ChatMessage::user(instruction));
            let reply = summarizer
                .summarize(SummaryCall {
                    role: SummaryRole::Single,
                    messages,
                    text_budget: sizes.text,
                    thinking_budget: sizes.thinking,
                    limit: sizes.limit,
                    window: input.window.window,
                    prompt_tokens: request_count,
                })
                .await;
            summary_calls += 1;
            usages.extend(reply.usage);
            match reply.text {
                Ok(text) if !text.trim().is_empty() => summary_text = Some(text),
                Ok(_) => failure = Some(SummaryFailure::Empty),
                Err(f) => failure = Some(f),
            }
        } else {
            // Each chunk and the join are new requests: they get the full `S + b`, and their
            // room is sized from it (not from the overflowing request's `W - C`).
            let chunk_limit = sizes.text + sizes.thinking;
            let cap = window_bound
                .map(|w| w - window::compaction_request_reserve(reserve, chunk_limit))
                .unwrap_or(i64::MAX / 4);
            // What these requests share with the run's own: the system prompt and the tools.
            let shared = p.min(messages_upper_bound(&system, &framing) + input.tools_bytes.max(0));
            let base = shared + instruction_tokens + framing.per_message * 2;
            let pieces: Vec<String> = history
                .iter()
                .zip(image_paths(history))
                .skip(layout.system_len)
                .map(|(message, path)| render_message(message, path.as_deref()))
                .collect();
            let join_overhead = shared
                + (join_instruction(sizes.text).len() + wishes.len()) as i64
                + framing.per_message * 2;
            let chunks = (cap - base - framing.per_message * 2 >= MIN_CHUNK_BYTES)
                .then(|| plan_chunks(&pieces, base, cap, &framing))
                // Too many calls: no summary call is made, the compaction is deterministic.
                .filter(|chunks| chunks.len() <= MAX_CHUNKS);
            // Each part's text is at most `S`, and small enough that all parts fit the join
            // request with the room each reply has for thinking (a reply can use it for text).
            // Parts below the smallest useful summary: deterministic too.
            let part_text = match chunks.as_ref().map_or(0, |chunks| chunks.len() as i64) {
                0 | 1 => sizes.text,
                of => sizes
                    .text
                    .min((cap - 1 - join_overhead) / of - framing.per_message - sizes.thinking),
            };
            let chunks = chunks.filter(|_| part_text >= sizes.text.min(MIN_PART_TOKENS));
            // A request's own limit: its text budget plus `b`, bounded by `W - C` of that request.
            let limit_for = |text: i64, count: i64| {
                let limit = text + sizes.thinking;
                input
                    .window
                    .window
                    .map_or(limit, |w| limit.min((w - count).max(1)))
            };
            if let Some(chunks) = chunks {
                kind = CompactionKind::Chunked;
                let of = chunks.len();
                let mut parts = Vec::new();
                for (n, chunk) in chunks.into_iter().enumerate() {
                    let mut messages = system.clone();
                    messages.push(ChatMessage::user(format!(
                        "Part {} of {of} of an earlier conversation:\n\n{chunk}\n\n{}{wishes}",
                        n + 1,
                        summary_instruction(part_text)
                    )));
                    let count = shared + messages_upper_bound(&messages[system.len()..], &framing);
                    let reply = summarizer
                        .summarize(SummaryCall {
                            role: SummaryRole::Chunk { n: n + 1, of },
                            messages,
                            text_budget: part_text,
                            thinking_budget: sizes.thinking,
                            limit: limit_for(part_text, count),
                            window: input.window.window,
                            prompt_tokens: count,
                        })
                        .await;
                    summary_calls += 1;
                    usages.extend(reply.usage);
                    match reply.text {
                        Ok(text) if !text.trim().is_empty() => parts.push(text),
                        Ok(_) => {
                            failure = Some(SummaryFailure::Empty);
                            break;
                        }
                        Err(f) => {
                            failure = Some(f);
                            break;
                        }
                    }
                }
                if failure.is_none() {
                    if parts.len() == 1 {
                        summary_text = parts.pop();
                    } else {
                        let mut messages = system.clone();
                        let joined = parts
                            .iter()
                            .enumerate()
                            .map(|(i, p)| format!("Part {}:\n{}", i + 1, p.trim()))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        messages.push(ChatMessage::user(format!(
                            "{joined}\n\n{}{wishes}",
                            join_instruction(sizes.text)
                        )));
                        // Each part's tokens are at most its bytes and at most `S + b` (its reply
                        // limit): a bound of the join request's prompt. It is checked against the
                        // window like any request.
                        let count = join_overhead
                            + parts
                                .iter()
                                .map(|part| {
                                    (part.len() as i64).min(part_text + sizes.thinking)
                                        + framing.per_message
                                })
                                .sum::<i64>();
                        if count < cap {
                            let reply = summarizer
                                .summarize(SummaryCall {
                                    role: SummaryRole::Join,
                                    messages,
                                    text_budget: sizes.text,
                                    thinking_budget: sizes.thinking,
                                    limit: limit_for(sizes.text, count),
                                    window: input.window.window,
                                    prompt_tokens: count,
                                })
                                .await;
                            summary_calls += 1;
                            usages.extend(reply.usage);
                            match reply.text {
                                Ok(text) if !text.trim().is_empty() => summary_text = Some(text),
                                Ok(_) => failure = Some(SummaryFailure::Empty),
                                Err(f) => failure = Some(f),
                            }
                        } else {
                            failure = Some(SummaryFailure::Overflow);
                        }
                    }
                }
            }
        }
        if let Some(SummaryFailure::Error(error)) = failure.clone() {
            return Err(CompactionError::Model(error));
        }
        failed = failure;
    }
    if input.request.is_some() && summary_text.is_none() {
        let why = match failed {
            Some(SummaryFailure::CutOff) => "the model's summary was cut off by its length limit",
            Some(SummaryFailure::Overflow) => {
                "the conversation does not fit the request for its summary"
            }
            Some(_) => "the model gave no summary",
            None => "the conversation is too large to summarise",
        };
        return Err(CompactionError::NoSummary(format!(
            "{why}: nothing was compacted"
        )));
    }

    let deterministic = summary_text.is_none();
    if deterministic {
        kind = CompactionKind::Deterministic;
    }

    let deterministic_budget = input
        .window
        .deterministic_budget(input.failed_count.unwrap_or(input.current_count));

    // Provisional archive covering every non-kept message: its id depends on
    // the cut, so compute the cut first from a size estimate of the summary.
    // The full text of a kept result that is cut goes to the archive too.
    let draft_archive_key = |cut: usize,
                             cuts: &[(usize, usize)]|
     -> Option<(String, String, usize)> {
        let mut archived: Vec<ChatMessage> = history[layout.system_len..layout.task_index].to_vec();
        archived.extend_from_slice(&history[layout.task_index + 1..cut]);
        archived.extend(cuts.iter().map(|(index, _)| history[*index].clone()));
        if archived.is_empty() {
            return None;
        }
        let id = archive_id(&archived);
        let json = serde_json::to_string(&archived).ok()?;
        Some((format!("context_archive_{id}"), json, archived.len()))
    };

    // Two passes: the summary's size (B) depends on the pointer text, and the
    // pointer text depends on the archive id, which depends on the cut. The
    // pointer has a fixed size, so size the summary message with a placeholder
    // key, choose the cut, then write the real key.
    let placeholder_key = format!("context_archive_{}", "0".repeat(64));
    let sized = if let Some(text) = summary_text.as_deref() {
        summary_message(text, Some(&placeholder_key), history.len())
    } else {
        pointer_message(Some(&placeholder_key), history.len())
    };
    let b = message_text_bytes(&sized) + framing.per_message;

    let kept_budget = if deterministic {
        if p + b > deterministic_budget {
            return Err(CompactionError::ContextOverflow(format!(
                "the system prompt, tools and task need {p} tokens but the budget after compaction is {deterministic_budget}"
            )));
        }
        deterministic_budget - p - b
    } else if input.trigger.is_some() || input.window.window.is_some() {
        window::kept_recent_budget(t, p, b)
    } else {
        // Unknown window, overflow recovery: half the failed request's C
        // minus P and B.
        (t / 2 - p - b).max(0)
    };
    let kept_budget = match input.request {
        Some(_) => kept_budget.min(input.current_count / 4),
        None => kept_budget,
    };

    // The budget of a deterministic compaction reaches to the trigger: a turn cut to fill it would
    // leave the next request nothing to grow into.
    let cut_budget = if deterministic {
        kept_budget / 2
    } else {
        kept_budget
    };
    let KeptTurns {
        first: first_kept,
        entries: kept_entries,
        cuts,
    } = choose_kept(&turns, history, kept_budget, cut_budget, &framing);
    let cut = turns.get(first_kept).map_or(history.len(), |t| t.0);
    let archive = draft_archive_key(cut, &cuts);
    let archive_key = archive.as_ref().map(|(k, _, _)| k.as_str());
    let archived = archive.as_ref().map_or(0, |(_, _, n)| *n);
    let summary = match summary_text.as_deref() {
        Some(text) => summary_message(text, archive_key, archived),
        None => pointer_message(archive_key, archived),
    };

    let mut new_history = system.clone();
    new_history.push(task.clone());
    new_history.push(summary.clone());
    let kept_from = new_history.len();
    new_history.extend_from_slice(&history[cut..]);
    if let Some(key) = archive_key {
        for (n, (index, limit)) in cuts.iter().enumerate() {
            new_history[kept_from + index - cut] =
                cut_result(&history[*index], *limit, key, archived - cuts.len() + n);
        }
    }
    keep_latest_images(&mut new_history[system.len() + 2..], KEPT_IMAGES);
    let new_layout = Layout {
        system_len: layout.system_len,
        task_index: layout.system_len,
    };
    // `P` plus each kept turn plus framing margin plus the summary's bytes.
    let first_request_count = p
        + kept_entries
            .iter()
            .map(|e| e.tokens + framing.per_message)
            .sum::<i64>()
        + message_text_bytes(&summary)
        + framing.per_message;

    if input.failed_count.is_some() && deterministic && !input.deterministic_only {
        warnings.push(Warning::new(
            "compaction_fallback",
            "the summary call returned no usable summary; earlier turns were replaced by a pointer to the archive",
        ));
    }

    Ok(CompactionOutcome {
        kept_messages: new_history.len() - system.len() - 2,
        history: new_history,
        layout: new_layout,
        kind,
        archive: archive.map(|(k, j, _)| (k, j)),
        first_request_count,
        kept_entries,
        usages,
        warnings,
        removed_messages: archived - cuts.len(),
        summary_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counting::Framing;
    use std::sync::Mutex;

    struct Fake {
        calls: Mutex<Vec<SummaryCall>>,
        reply: Mutex<Vec<SummaryReply>>,
    }
    impl Fake {
        fn ok(text: &str) -> Self {
            Self::with(vec![SummaryReply {
                text: Ok(text.into()),
                usage: None,
                failed_attempts: Vec::new(),
            }])
        }
        fn with(replies: Vec<SummaryReply>) -> Self {
            Fake {
                calls: Mutex::new(vec![]),
                reply: Mutex::new(replies),
            }
        }
    }
    #[async_trait]
    impl Summarizer for Fake {
        async fn summarize(&self, call: SummaryCall) -> SummaryReply {
            self.calls.lock().unwrap().push(call);
            let mut r = self.reply.lock().unwrap();
            if r.len() > 1 {
                r.remove(0)
            } else {
                r[0].clone()
            }
        }
    }

    fn m(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: vec![MessagePart::text(text)],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    /// system, task, then `turns` assistant+tool pairs of `size` bytes each.
    fn conversation(turns: usize, size: usize) -> (Vec<ChatMessage>, TokenLedger, Layout) {
        let f = Framing::verified(4, 1_600);
        let lay = Layout {
            system_len: 1,
            task_index: 1,
        };
        let mut l = TokenLedger::new(f);
        let mut h = vec![m("system", "SYSTEM"), m("user", "the original task")];
        l.observe(&h, lay, Some(1_000));
        let mut total = 1_000;
        for i in 0..turns {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"x".repeat(size)));
            total += size as i64 / 4;
            l.observe(&h, lay, Some(total as u64));
        }
        (h, l, lay)
    }

    fn input<'a>(
        h: &'a [ChatMessage],
        lay: Layout,
        window: WindowParams,
        current: i64,
    ) -> CompactionInput<'a> {
        CompactionInput {
            history: h,
            layout: lay,
            window,
            ceiling_active: true,
            trigger: window.trigger(true),
            failed_count: None,
            current_count: current,
            tools_bytes: 500,
            thinking_budget: 0,
            deterministic_only: false,
            request: None,
        }
    }

    #[tokio::test]
    async fn summary_keeps_task_verbatim_and_latest_turns() {
        let (h, l, lay) = conversation(24, 4_000);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let current = l.current(&h).tokens;
        let fake = Fake::ok("## Task\ndo the thing");
        let out = compact(input(&h, lay, window, current), &l, &fake)
            .await
            .unwrap();
        assert_eq!(out.kind, CompactionKind::Summary);
        assert_eq!(
            Some(out.history[0].text())
                .filter(|t| !t.is_empty())
                .as_deref(),
            Some("SYSTEM")
        );
        assert_eq!(
            Some(out.history[1].text())
                .filter(|t| !t.is_empty())
                .as_deref(),
            Some("the original task")
        );
        assert!(out.history[2].text().contains("do the thing"));
        assert!(out.history.len() < h.len());
        // kept turns are a verbatim suffix of the old history
        let kept = &out.history[3..];
        assert_eq!(kept, &h[h.len() - kept.len()..]);
        assert!(kept[0].role != "tool");
        // archive holds the removed messages
        let (key, json) = out.archive.clone().unwrap();
        assert!(is_context_archive_key(&key));
        let archived: Vec<ChatMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(archived.len() + kept.len() + 2, h.len());
        // request: the conversation's own prefix, byte for byte, plus the instruction
        let calls = fake.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].messages[..h.len()], h[..]);
        assert!(calls[0]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("Next step"));
        // first request after the compaction is below T - (T-P-B)/2 by ish's count
        let t = window.trigger(true).unwrap();
        assert!(
            out.first_request_count < t,
            "{} < {t}",
            out.first_request_count
        );
    }

    #[tokio::test]
    async fn empty_or_cut_off_summary_falls_back_to_deterministic() {
        for failure in [
            SummaryFailure::Empty,
            SummaryFailure::CutOff,
            SummaryFailure::Overflow,
        ] {
            let (h, l, lay) = conversation(30, 4_000);
            let window = WindowParams::new(Some(32_768), Some(1_024), None);
            let fake = Fake::with(vec![SummaryReply {
                text: Err(failure.clone()),
                usage: None,
                failed_attempts: Vec::new(),
            }]);
            let out = compact(input(&h, lay, window, l.current(&h).tokens), &l, &fake)
                .await
                .unwrap();
            assert_eq!(out.kind, CompactionKind::Deterministic, "{failure:?}");
            assert!(out.history[2].text().contains("archived under"));
            assert_eq!(
                Some(out.history[1].text())
                    .filter(|t| !t.is_empty())
                    .as_deref(),
                Some("the original task")
            );
        }
        // a provider error is an error, not a silent fallback
        let (h, l, lay) = conversation(30, 4_000);
        let fake = Fake::with(vec![SummaryReply {
            text: Err(SummaryFailure::Error(crate::models::ModelError::Other(
                "boom".into(),
            ))),
            usage: None,
            failed_attempts: Vec::new(),
        }]);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let err = compact(input(&h, lay, window, 1), &l, &fake)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CompactionError::Model(crate::models::ModelError::Other("boom".into()))
        );
    }

    #[tokio::test]
    async fn deterministic_compaction_at_4096_window_fits_the_retry() {
        // W = 4,096, L = 1,024: 1,000-token mandatory part, 10,000-token history.
        let f = Framing::verified(4, 1_600);
        let lay = Layout {
            system_len: 1,
            task_index: 1,
        };
        let mut l = TokenLedger::new(f);
        let mut h = vec![m("system", "S"), m("user", "task")];
        l.observe(&h, lay, Some(1_000));
        let mut total = 1_000u64;
        for i in 0..10 {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"y".repeat(4_000)));
            total += 1_000;
            l.observe(&h, lay, Some(total));
        }
        let window = WindowParams::new(Some(4_096), Some(1_024), None);
        let mut inp = input(&h, lay, window, 11_000);
        inp.trigger = None;
        inp.failed_count = Some(11_000);
        inp.deterministic_only = true;
        let out = compact(inp, &l, &Fake::ok("unused")).await.unwrap();
        assert_eq!(out.kind, CompactionKind::Deterministic);
        // budget = 4,096 - 1,024 - 1,024 = 2,048 tokens, so the retried
        // request (count by ish's bound) fits in W - R.
        assert!(
            out.first_request_count <= 2_048,
            "{}",
            out.first_request_count
        );
        assert!(out.first_request_count + 1_024 <= 4_096);
        assert_eq!(out.summary_calls, 0);
    }

    #[tokio::test]
    async fn mandatory_part_that_cannot_fit_ends_context_overflow() {
        let f = Framing::verified(4, 1_600);
        let lay = Layout {
            system_len: 1,
            task_index: 1,
        };
        let mut l = TokenLedger::new(f);
        let h = vec![
            m("system", "S"),
            m("user", "task"),
            m("assistant", "a"),
            m("tool", "b"),
        ];
        l.observe(&h[..2], lay, Some(3_000));
        let window = WindowParams::new(Some(4_096), Some(1_024), None);
        let mut inp = input(&h, lay, window, 3_100);
        inp.trigger = None;
        inp.deterministic_only = true;
        let err = compact(inp, &l, &Fake::ok("x")).await.unwrap_err();
        assert!(matches!(err, CompactionError::ContextOverflow(_)));
    }

    #[tokio::test]
    async fn p_counts_the_tools_when_the_ledger_has_no_count_yet() {
        // The first request failed: the ledger saw no reply, so P is the bytes of the system
        // prompt, the tools and the task, and the first request after the compaction starts
        // from that.
        let (h, _, lay) = conversation(6, 400);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let fresh = || TokenLedger::new(Framing::verified(4, 1_600));
        let run = |tools_bytes: i64| {
            let h = &h;
            let ledger = fresh();
            async move {
                let mut inp = input(h, lay, window, 20_000);
                inp.tools_bytes = tools_bytes;
                inp.failed_count = Some(20_000);
                inp.deterministic_only = true;
                compact(inp, &ledger, &Fake::ok("x")).await.unwrap()
            }
        };
        let without = run(0).await;
        let with = run(6_000).await;
        assert_eq!(
            with.first_request_count - without.first_request_count,
            6_000,
            "the request carries the tool schemas"
        );
    }

    #[tokio::test]
    async fn unknown_window_deterministic_uses_half_the_failed_count() {
        let (h, l, lay) = conversation(40, 4_000);
        let window = WindowParams::new(None, None, None);
        let failed = l.current(&h).tokens;
        let mut inp = input(&h, lay, window, failed);
        inp.trigger = None;
        inp.failed_count = Some(failed);
        inp.deterministic_only = true;
        let out = compact(inp, &l, &Fake::ok("x")).await.unwrap();
        assert!(
            out.first_request_count <= failed / 2 + 20,
            "{} vs {}",
            out.first_request_count,
            failed / 2
        );
        assert!(out.first_request_count > 0);
    }

    #[tokio::test]
    async fn too_large_history_is_summarised_in_chunks_each_below_the_limit() {
        // 12 turns of 20 KB each is far above a 32k window.
        let (h, l, lay) = conversation(12, 20_000);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let current = l.current(&h).tokens;
        assert!(current > 32_768);
        let fake = Fake::ok("part summary");
        let out = compact(input(&h, lay, window, current), &l, &fake)
            .await
            .unwrap();
        assert_eq!(out.kind, CompactionKind::Chunked);
        let calls = fake.calls.lock().unwrap();
        assert!(calls.len() >= 3, "{} calls", calls.len());
        assert!(matches!(calls.last().unwrap().role, SummaryRole::Join));
        let (r, _) = window.reserve_and_margin(true).unwrap();
        let cap = 32_768
            - window::compaction_request_reserve(
                r,
                calls[0].text_budget + calls[0].thinking_budget,
            );
        for c in calls.iter() {
            // The model layer gets the window and the request's count, and the limit fits both.
            assert_eq!(c.window, Some(32_768));
            assert!(c.prompt_tokens + c.limit <= 32_768);
            let bytes: i64 = c
                .messages
                .iter()
                .map(|m| message_upper_bound(m, l.framing()))
                .sum();
            assert!(
                bytes + 500 < cap,
                "request of {bytes} must stay under {cap}"
            );
            if matches!(c.role, SummaryRole::Chunk { .. }) {
                // chunk requests carry the system prompt
                assert_eq!(
                    Some(c.messages[0].text())
                        .filter(|t| !t.is_empty())
                        .as_deref(),
                    Some("SYSTEM")
                );
            }
        }
    }

    #[tokio::test]
    async fn a_request_puts_its_wishes_in_every_summary_call_and_keeps_less() {
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        // one call
        let (h, l, lay) = conversation(24, 4_000);
        let current = l.current(&h).tokens;
        let by_itself = compact(input(&h, lay, window, current), &l, &Fake::ok("short"))
            .await
            .unwrap();
        let fake = Fake::ok("short");
        let mut request = input(&h, lay, window, current);
        request.request = Some("Keep the names of the files.");
        let out = compact(request, &l, &fake).await.unwrap();
        assert_eq!(out.kind, CompactionKind::Summary);
        assert!(out.history.len() < by_itself.history.len());
        let says = |call: &SummaryCall, what: &str| {
            let last = call.messages.last().unwrap().text();
            last.contains(what)
        };
        let first = fake.calls.lock().unwrap()[0].clone();
        assert!(says(&first, "Keep the names of the files.") && says(&first, "Next step"));
        // several, which still fit the window with the longest wishes
        let (h, l, lay) = conversation(12, 20_000);
        let fake = Fake::ok("part summary");
        let mut request = input(&h, lay, window, 40_000);
        let wishes = "Keep the names. ".repeat(250);
        request.request = Some(&wishes);
        let out = compact(request, &l, &fake).await.unwrap();
        assert_eq!(out.kind, CompactionKind::Chunked);
        for call in fake.calls.lock().unwrap().iter() {
            assert!(says(call, wishes.trim()), "{:?}", call.role);
            let bytes = crate::counting::messages_upper_bound(&call.messages, l.framing());
            assert!(bytes + call.limit <= 32_768, "{bytes} + {}", call.limit);
        }
    }

    /// Replies as long as each call allows, a byte for a token.
    struct Wordy(Mutex<Vec<SummaryCall>>);

    #[async_trait]
    impl Summarizer for Wordy {
        async fn summarize(&self, call: SummaryCall) -> SummaryReply {
            let text = "w".repeat(call.limit as usize);
            self.0.lock().unwrap().push(call);
            SummaryReply {
                text: Ok(text),
                usage: None,
                failed_attempts: Vec::new(),
            }
        }
    }

    #[tokio::test]
    async fn the_join_of_the_longest_parts_has_room_for_the_wishes() {
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let wishes = "Keep the names. ".repeat(250);
        let (mut summarised, mut too_large) = (0, 0);
        for turns in 2..14 {
            let (h, l, lay) = conversation(turns, 20_000);
            let wordy = Wordy(Mutex::new(Vec::new()));
            let mut request = input(&h, lay, window, 40_000);
            request.thinking_budget = 3_000;
            request.request = Some(&wishes);
            let outcome = compact(request, &l, &wordy).await;
            let calls = wordy.0.lock().unwrap();
            let joins: Vec<_> = calls
                .iter()
                .filter(|call| matches!(call.role, SummaryRole::Join))
                .collect();
            for join in &joins {
                let bytes = crate::counting::messages_upper_bound(&join.messages, l.framing());
                let room = join.text_budget + join.thinking_budget;
                assert!(bytes + room <= 32_768, "{turns} turns: {bytes} + {room}");
                assert!(
                    join.messages
                        .iter()
                        .any(|m| m.text().contains(wishes.trim())),
                    "{turns} turns: the wishes are not in the join"
                );
            }
            match outcome {
                Ok(out) => {
                    summarised += 1;
                    assert_eq!(out.kind, CompactionKind::Chunked, "{turns} turns");
                    assert_eq!(out.summary_calls, calls.len(), "{turns} turns");
                    assert_eq!(joins.len(), 1, "{turns} turns");
                    assert!(out.first_request_count < window.trigger(true).unwrap());
                }
                // too much to summarise in a few calls: said, and nothing is compacted
                Err(CompactionError::NoSummary(message)) => {
                    too_large += 1;
                    assert!(message.contains("too large"), "{turns} turns: {message}");
                }
                Err(other) => panic!("{turns} turns: {other:?}"),
            }
        }
        assert!(summarised > 0 && too_large > 0, "{summarised} {too_large}");
    }

    #[tokio::test]
    async fn a_request_without_a_usable_summary_fails_and_says_why() {
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        for (turns, size, reply, why) in [
            (24, 4_000, " ", "no summary"),
            // more than a few calls could summarise
            (120, 20_000, "part summary", "too large"),
        ] {
            let (h, l, lay) = conversation(turns, size);
            let mut request = input(&h, lay, window, l.current(&h).tokens);
            request.request = Some("");
            match compact(request, &l, &Fake::ok(reply)).await {
                Err(CompactionError::NoSummary(message)) => {
                    assert!(message.contains(why), "{message}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn chunk_calls_of_a_thinking_model_are_made_only_when_their_join_fits() {
        // Replies longer than their text budget in bytes, within their limit in tokens.
        for (turns, chunked) in [(4, true), (10, false)] {
            let (h, l, lay) = conversation(turns, 20_000);
            let window = WindowParams::new(Some(32_768), Some(1_024), None);
            let fake = Fake::ok(&"word ".repeat(900));
            let mut request = input(&h, lay, window, 40_000);
            request.thinking_budget = 4_096;
            let out = compact(request, &l, &fake).await.unwrap();
            let calls = fake.calls.lock().unwrap();
            if chunked {
                assert_eq!(out.kind, CompactionKind::Chunked);
                assert!(matches!(calls.last().unwrap().role, SummaryRole::Join));
            } else {
                assert_eq!(out.kind, CompactionKind::Deterministic);
                assert_eq!(calls.len(), 0, "no call is billed for nothing");
            }
        }
    }

    #[tokio::test]
    async fn a_transcript_needing_too_many_chunks_is_compacted_without_summary_calls() {
        let (h, l, lay) = conversation(120, 20_000);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let current = l.current(&h).tokens;
        let fake = Fake::ok("part summary");
        let out = compact(input(&h, lay, window, current), &l, &fake)
            .await
            .unwrap();
        assert_eq!(out.kind, CompactionKind::Deterministic);
        assert_eq!(
            fake.calls.lock().unwrap().len(),
            0,
            "no call is billed for nothing"
        );
        assert_eq!(out.summary_calls, 0);
    }

    #[tokio::test]
    async fn a_small_window_overflow_is_compacted_without_summary_calls() {
        // An 8k window (a local model): a chunk would hold almost no transcript.
        let (h, l, lay) = conversation(6, 4_000);
        let window = WindowParams::new(Some(8_192), Some(1_024), None);
        let current = l.current(&h).tokens;
        let fake = Fake::ok("part summary");
        let mut overflow = input(&h, lay, window, current.max(9_000));
        overflow.failed_count = Some(current.max(9_000));
        let out = compact(overflow, &l, &fake).await.unwrap();
        assert_eq!(out.kind, CompactionKind::Deterministic);
        assert_eq!(fake.calls.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn an_overflow_with_an_unknown_window_sends_a_smaller_summary_request() {
        let (h, l, lay) = conversation(12, 20_000);
        let window = WindowParams::new(None, Some(1_024), None);
        let current = l.current(&h).tokens;
        let fake = Fake::ok("part summary");
        let mut overflow = input(&h, lay, window, current);
        overflow.trigger = None;
        overflow.failed_count = Some(current);
        compact(overflow, &l, &fake).await.unwrap();
        let calls = fake.calls.lock().unwrap();
        assert!(!calls.is_empty());
        assert!(
            calls.iter().all(|c| c.prompt_tokens < current),
            "every summary request is smaller than the one that overflowed"
        );
    }

    #[tokio::test]
    async fn one_oversized_message_is_cut_head_and_tail() {
        let f = Framing::verified(4, 1_600);
        let lay = Layout {
            system_len: 1,
            task_index: 1,
        };
        let mut l = TokenLedger::new(f);
        let mut h = vec![m("system", "SYSTEM"), m("user", "task")];
        l.observe(&h, lay, Some(500));
        h.push(m("assistant", "a"));
        let big = format!("HEAD{}TAIL", "z".repeat(400_000));
        h.push(m("tool", &big));
        l.observe(&h, lay, Some(100_000));
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let fake = Fake::ok("s");
        let out = compact(input(&h, lay, window, 100_000), &l, &fake)
            .await
            .unwrap();
        assert_eq!(out.kind, CompactionKind::Chunked);
        let calls = fake.calls.lock().unwrap();
        let body = calls[0].messages.last().unwrap().text();
        assert!(body.contains("HEAD") && body.contains("TAIL"));
        assert!(body.len() < 40_000);
        // the full text stays in the archive
        let (_, json) = out.archive.unwrap();
        assert!(json.contains(&"z".repeat(1_000)));
    }

    fn call(id: &str, path: &str) -> ChatMessage {
        ChatMessage {
            tool_calls: Some(vec![crate::types::ToolCall {
                id: id.into(),
                name: "read".into(),
                arguments: serde_json::json!({ "path": path }),
            }]),
            ..ChatMessage::assistant("")
        }
    }

    #[tokio::test]
    async fn a_large_result_of_a_kept_turn_is_cut_and_its_full_text_archived() {
        for deterministic in [false, true] {
            let (mut h, mut l, lay) = conversation(3, 2_000);
            let big = format!("HEAD{}TAIL", "é".repeat(60_000));
            h.push(call("big", "big.txt"));
            h.push(ChatMessage::tool(big.clone(), "big", Some("read".into())));
            h.push(ChatMessage::tool("small", "other", Some("read".into())));
            l.observe(&h, lay, Some(31_000));
            h.push(m("assistant", "latest"));
            h.push(m("tool", "latest result"));
            l.observe(&h, lay, Some(31_010));
            let window = WindowParams::new(Some(32_768), Some(1_024), None);
            let mut request = input(&h, lay, window, 31_010);
            request.deterministic_only = deterministic;
            let out = compact(request, &l, &Fake::ok("s")).await.unwrap();
            // the turn with the large result is kept, and so is every turn after it
            let kept = &out.history[3..];
            let at = kept.iter().position(|m| m.tool_calls.is_some()).unwrap();
            assert_eq!(kept[at + 2..], h[h.len() - 3..], "the rest is verbatim");
            let text = kept[at + 1].text();
            assert!(text.len() <= CAP_CHARS, "{}", text.len());
            assert!(text.starts_with("HEAD") && text.ends_with("TAIL"));
            assert!(out.first_request_count < window.trigger(true).unwrap());
            let bytes = messages_upper_bound(&out.history[2..], l.framing());
            assert!(out.first_request_count <= 1_000 + bytes);
            // the marker's call answers the full text
            let (key, json) = out.archive.clone().unwrap();
            let id = key.clone();
            assert!(text.contains(&id), "{text}");
            let offset: u64 = text
                .split("`offset` ")
                .nth(1)
                .and_then(|rest| rest.split(' ').next())
                .unwrap()
                .parse()
                .unwrap();
            let archives = std::collections::HashMap::from([(key, json)]);
            let (mut read, mut from) = (String::new(), Some(0));
            while let Some(char_offset) = from {
                let page = read_context_archive(
                    &serde_json::json!({
                        "archive_id": id, "offset": offset, "char_offset": char_offset
                    }),
                    &archives,
                )
                .unwrap();
                let page: serde_json::Value = serde_json::from_str(&page).unwrap();
                read.push_str(page["messages"][0]["content"][0]["text"].as_str().unwrap());
                from = page["next_char_offset"].as_u64();
            }
            assert_eq!(read, big);
            assert_eq!(
                out.removed_messages + out.kept_messages + 2,
                h.len(),
                "a cut message is kept, not removed"
            );
        }
    }

    #[tokio::test]
    async fn results_that_cannot_be_cut_to_fit_are_not_kept() {
        // The reply itself is larger than the budget: cutting its result does not help.
        let (mut h, mut l, lay) = conversation(1, 400);
        h.push(m("assistant", &"r".repeat(60_000)));
        h.push(m("tool", &"x".repeat(60_000)));
        l.observe(&h, lay, Some(28_000));
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let out = compact(input(&h, lay, window, 28_000), &l, &Fake::ok("s"))
            .await
            .unwrap();
        assert_eq!(out.kept_messages, 0);
        assert!(out.kept_entries.is_empty());
    }

    #[tokio::test]
    async fn chunk_and_join_requests_leave_room_for_the_tools() {
        let (h, l, lay) = conversation(6, 20_000);
        let window = WindowParams::new(Some(32_768), Some(1_024), None);
        let run = |tools_bytes: i64| {
            let (h, l) = (&h, &l);
            async move {
                let fake = Fake::ok("part summary");
                let mut request = input(h, lay, window, 40_000);
                request.tools_bytes = tools_bytes;
                compact(request, l, &fake).await.unwrap();
                fake.calls.into_inner().unwrap()
            }
        };
        let (none, some) = (run(0).await, run(700).await);
        assert_eq!(none.len(), some.len());
        let join = some.last().unwrap();
        assert_eq!(join.role, SummaryRole::Join);
        assert_eq!(join.prompt_tokens - none.last().unwrap().prompt_tokens, 700);
        for call in &some {
            let bytes = messages_upper_bound(&call.messages, l.framing());
            if call.role != SummaryRole::Join {
                assert_eq!(call.prompt_tokens, bytes + 700);
            }
            assert!(bytes + 700 + call.limit <= 32_768);
        }
    }

    #[test]
    fn an_image_note_names_the_file_of_the_call() {
        let mut messages = vec![
            call("c1", "shots/a.png"),
            ChatMessage::tool_parts(
                vec![MessagePart::image("image/png", "AAAA")],
                "c1".to_string(),
                Some("read".into()),
            ),
        ];
        let paths = image_paths(&messages);
        assert!(render_message(&messages[1], paths[1].as_deref())
            .contains("[image: image/png, file shots/a.png]"));
        keep_latest_images(&mut messages, 0);
        assert_eq!(
            messages[1].text(),
            "[image removed by compaction: image/png, about 3 bytes, file shots/a.png]"
        );
    }

    #[test]
    fn head_tail_follows_the_output_cap() {
        let text: String = (0..13_000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let cut = head_tail_chars(&text, CAP_CHARS, CAP_HEAD_CHARS, CAP_TAIL_CHARS, "n");
        assert!(cut.starts_with(&text[..4_000]));
        assert!(cut.ends_with(&text[text.len() - 8_000..]));
        assert!(cut.contains("1000 characters omitted"));
        assert_eq!(
            head_tail_chars("short", CAP_CHARS, 4_000, 8_000, "n"),
            "short"
        );
        // exactly at the cap: unchanged
        let at = "q".repeat(12_000);
        assert_eq!(head_tail_chars(&at, CAP_CHARS, 4_000, 8_000, "n"), at);
    }

    #[test]
    fn trim_to_bytes_respects_utf8_boundaries() {
        let s = "é".repeat(1_000);
        let t = trim_to_bytes(&s, 301);
        assert!(t.len() <= 301);
        assert!(std::str::from_utf8(t.as_bytes()).is_ok());
        assert!(t.starts_with('é') && t.ends_with('é'));
    }

    #[test]
    fn a_compaction_keeps_the_latest_ten_images_and_notes_the_rest() {
        let mut messages: Vec<ChatMessage> = (0..14)
            .map(|i| {
                ChatMessage::tool_parts(
                    vec![
                        MessagePart::text(format!("r{i}")),
                        MessagePart::image("image/png", "AAAA"),
                    ],
                    format!("c{i}"),
                    Some("read".into()),
                )
            })
            .collect();
        keep_latest_images(&mut messages, KEPT_IMAGES);
        let images = |m: &ChatMessage| {
            m.content
                .iter()
                .filter(|p| matches!(p, MessagePart::Image { .. }))
                .count()
        };
        assert_eq!(messages.iter().map(images).sum::<usize>(), 10);
        assert_eq!(images(&messages[0]), 0);
        assert!(messages[0].text().contains("image removed by compaction"));
        assert_eq!(images(&messages[13]), 1);
    }
}

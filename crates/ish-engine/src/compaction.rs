//! Context compaction (plan A.8).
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

use crate::counting::{message_text_bytes, message_upper_bound, Framing, Layout, TokenLedger};
use crate::types::{ChatMessage, ModelUsage, Warning};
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

/// Inline limits of the output cap's head-and-tail rule (B.2), reused to cut a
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
about {text_budget_tokens} tokens. Reply with the merged summary only."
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

fn render_message(m: &ChatMessage) -> String {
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
        if let crate::types::MessagePart::Image { media_type, .. } = part {
            s.push_str(&format!("[image: {media_type}]\n"));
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

fn archive_id(messages: &[ChatMessage]) -> String {
    let bytes = serde_json::to_vec(messages).unwrap_or_default();
    crate::crypto::hash_sha256(&bytes)
}

/// Images the new prefix keeps after a compaction.
pub const KEPT_IMAGES: usize = 10;

/// Replace every image but the latest `keep` with a text note (plan B.6:
/// images are never replaced between compactions, only by one).
fn keep_latest_images(messages: &mut [ChatMessage], keep: usize) {
    let mut seen = 0usize;
    for message in messages.iter_mut().rev() {
        for part in message.content.iter_mut().rev() {
            if let crate::types::MessagePart::Image { media_type, data } = part {
                seen += 1;
                if seen > keep {
                    let bytes = data.len() / 4 * 3;
                    *part = crate::types::MessagePart::text(format!(
                        "[image removed by compaction: {media_type}, about {bytes} bytes]"
                    ));
                }
            }
        }
    }
}

fn first_kept_is_valid(m: &ChatMessage) -> bool {
    m.role != "tool"
}

/// Choose the latest turns whose recorded counts (plus the framing margin) fit
/// `budget`, cutting only at turn boundaries. Returns the index into
/// `turns` of the first kept turn.
fn choose_kept(
    turns: &[(usize, usize, i64)],
    history: &[ChatMessage],
    budget: i64,
    margin: i64,
) -> usize {
    let mut used = 0;
    let mut first = turns.len();
    for (i, (start, _end, tokens)) in turns.iter().enumerate().rev() {
        let cost = tokens + margin;
        if used + cost > budget {
            break;
        }
        used += cost;
        if first_kept_is_valid(&history[*start]) {
            first = i;
        }
    }
    // never start on a tool result
    while first < turns.len() && !first_kept_is_valid(&history[turns[first].0]) {
        first += 1;
    }
    first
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
    let system: Vec<ChatMessage> = history[..layout.system_len].to_vec();
    let task = history[layout.task_index].clone();
    // P counts the tool schemas too (the request carries them); a ledger without a count
    // yet (the first request failed) adds their bytes to the system prompt and the task.
    let p = ledger.mandatory().unwrap_or_else(|| {
        crate::counting::messages_upper_bound(&system, &framing)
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
        .filter(|(start, _, _)| *start > layout.task_index)
        .collect();
    let covered = turns.last().map_or(layout.task_index + 1, |t| t.1);
    if covered < history.len() {
        let tail = &history[covered..];
        turns.push((
            covered,
            history.len(),
            crate::counting::messages_upper_bound(tail, &framing),
        ));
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
            let base = p.saturating_sub(message_upper_bound(&task, &framing))
                + instruction_tokens
                + framing.per_message * 2;
            let pieces: Vec<String> = history[layout.system_len..]
                .iter()
                .map(render_message)
                .collect();
            let system_count = crate::counting::messages_upper_bound(&system, &framing);
            let join_overhead = system_count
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
                    let count = crate::counting::messages_upper_bound(&messages, &framing);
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
    let draft_archive_key = |cut: usize| -> Option<(String, String, usize)> {
        let mut archived: Vec<ChatMessage> = history[layout.system_len..layout.task_index].to_vec();
        archived.extend_from_slice(&history[layout.task_index + 1..cut]);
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

    let first_kept = choose_kept(&turns, history, kept_budget, framing.per_message);
    let cut = turns.get(first_kept).map_or(history.len(), |t| t.0);
    let archive = draft_archive_key(cut);
    let archive_key = archive.as_ref().map(|(k, _, _)| k.as_str());
    let removed = archive.as_ref().map_or(0, |(_, _, n)| *n);
    let summary = match summary_text.as_deref() {
        Some(text) => summary_message(text, archive_key, removed),
        None => pointer_message(archive_key, removed),
    };

    let mut new_history = system.clone();
    new_history.push(task.clone());
    new_history.push(summary.clone());
    new_history.extend_from_slice(&history[cut..]);
    keep_latest_images(&mut new_history[system.len() + 2..], KEPT_IMAGES);
    let kept_entries: Vec<crate::counting::Entry> = turns[first_kept..]
        .iter()
        .map(|(s, e, tokens)| crate::counting::Entry {
            messages: e - s,
            tokens: *tokens,
            bounded: false,
        })
        .collect();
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
        usages,
        warnings,
        removed_messages: removed,
        summary_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::counting::{CountKind, Framing};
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
            content: vec![crate::types::MessagePart::text(text)],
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
    async fn the_next_requests_do_not_trigger_another_compaction() {
        let (h, l, lay) = conversation(60, 4_000);
        let window = WindowParams::new(Some(131_072), Some(8_192), None);
        let current = l.current(&h).tokens;
        let out = compact(
            input(&h, lay, window, current),
            &l,
            &Fake::ok(&"s".repeat(16_000)),
        )
        .await
        .unwrap();
        let t = window.trigger(true).unwrap();
        // after the compaction the count leaves room for further turns
        assert!(
            out.first_request_count < t - 2 * 1_000,
            "{} vs {t}",
            out.first_request_count
        );
        let (_, p, _) = (0, l.mandatory().unwrap(), 0);
        assert!(p > 0);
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
        let mut joined = 0;
        for turns in 2..14 {
            let (h, l, lay) = conversation(turns, 20_000);
            let wordy = Wordy(Mutex::new(Vec::new()));
            let mut request = input(&h, lay, window, 40_000);
            request.thinking_budget = 3_000;
            request.request = Some(&wishes);
            let _ = compact(request, &l, &wordy).await;
            for call in wordy.0.lock().unwrap().iter() {
                if matches!(call.role, SummaryRole::Join) {
                    joined += 1;
                    let bytes = crate::counting::messages_upper_bound(&call.messages, l.framing());
                    let room = call.text_budget + call.thinking_budget;
                    assert!(bytes + room <= 32_768, "{turns} turns: {bytes} + {room}");
                }
            }
        }
        assert!(joined > 0);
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
                        crate::types::MessagePart::text(format!("r{i}")),
                        crate::types::MessagePart::image("image/png", "AAAA"),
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
                .filter(|p| matches!(p, crate::types::MessagePart::Image { .. }))
                .count()
        };
        assert_eq!(messages.iter().map(images).sum::<usize>(), 10);
        assert_eq!(images(&messages[0]), 0);
        assert!(messages[0].text().contains("image removed by compaction"));
        assert_eq!(images(&messages[13]), 1);
    }

    #[test]
    fn count_kind_is_visible_to_callers() {
        assert_ne!(CountKind::UpperBound, CountKind::Estimate);
    }
}

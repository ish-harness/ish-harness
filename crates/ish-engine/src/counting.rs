//! Token counting for the compaction trigger and the reply limit.
//!
//! `C` is the prompt count the provider reported for the previous request plus
//! an estimate of only what was appended since. Text counts as its UTF-8 byte
//! length (an upper bound for every tokenizer). Per-message framing and
//! per-image cost come from a table of verified provider figures; when an item
//! has no verified entry, `C` is marked an estimate (32 tokens per message,
//! 3,000 per image) and the request's safety rests on overflow recovery.

use crate::types::ChatMessage;

/// Framing figures for one provider/model (the model-limits table's entry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Framing {
    /// Tokens of framing per message.
    pub per_message: i64,
    /// Maximum tokens per image.
    pub per_image: i64,
    /// Both figures cite a provider document that bounds the *input* count the
    /// provider enforces.
    pub message_verified: bool,
    pub image_verified: bool,
}

impl Framing {
    /// The fallback for an unknown provider.
    pub const ESTIMATE: Framing = Framing {
        per_message: 32,
        per_image: 3_000,
        message_verified: false,
        image_verified: false,
    };

    pub const fn verified(per_message: i64, per_image: i64) -> Framing {
        Framing {
            per_message,
            per_image,
            message_verified: true,
            image_verified: true,
        }
    }
}

impl Default for Framing {
    fn default() -> Self {
        Framing::ESTIMATE
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CountKind {
    /// Every added item has a verified table entry.
    UpperBound,
    /// An unknown provider, an image without a documented maximum, or a
    /// provider that reports no usage.
    Estimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Count {
    pub tokens: i64,
    pub kind: CountKind,
}

/// UTF-8 bytes of the text parts of a message: its content, and for an
/// assistant message every serialized tool call (id, name, arguments).
/// Image data never counts as bytes.
pub fn message_text_bytes(message: &ChatMessage) -> i64 {
    let mut bytes = 0_i64;
    for part in &message.content {
        match part {
            crate::types::MessagePart::Text { text } => bytes += text.len() as i64,
            crate::types::MessagePart::Image { .. } => {}
            // Reasoning is sent back verbatim, so every field counts.
            crate::types::MessagePart::Reasoning {
                text,
                signature,
                encrypted,
                provider_data,
            } => {
                bytes += text.as_ref().map_or(0, |t| t.len() as i64);
                bytes += signature.as_ref().map_or(0, |t| t.len() as i64);
                bytes += encrypted.as_ref().map_or(0, |t| t.len() as i64);
                bytes += provider_data
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok())
                    .map_or(0, |t| t.len() as i64);
            }
        }
    }
    if let Some(name) = message.name.as_deref() {
        bytes += name.len() as i64;
    }
    if let Some(id) = message.tool_call_id.as_deref() {
        bytes += id.len() as i64;
    }
    for call in message.tool_calls.iter().flatten() {
        bytes += call.id.len() as i64 + call.name.len() as i64;
        bytes += serde_json::to_string(&call.arguments).map_or(0, |s| s.len() as i64);
    }
    bytes
}

/// Images carried by a message.
pub fn message_image_count(message: &ChatMessage) -> i64 {
    message
        .content
        .iter()
        .filter(|part| matches!(part, crate::types::MessagePart::Image { .. }))
        .count() as i64
}

/// Byte-bound token count of one message, with its framing and images.
pub fn message_upper_bound(message: &ChatMessage, framing: &Framing) -> i64 {
    message_text_bytes(message)
        + framing.per_message
        + message_image_count(message) * framing.per_image
}

pub fn messages_upper_bound(messages: &[ChatMessage], framing: &Framing) -> i64 {
    messages
        .iter()
        .map(|m| message_upper_bound(m, framing))
        .sum()
}

fn kind_for(messages: &[ChatMessage], framing: &Framing) -> CountKind {
    let has_images = messages.iter().any(|m| message_image_count(m) > 0);
    if framing.message_verified && (!has_images || framing.image_verified) {
        CountKind::UpperBound
    } else {
        CountKind::Estimate
    }
}

/// Tokens recorded for a run of messages added to the history together (a
/// "turn": the assistant reply and its tool results, or the task).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Messages the entry covers.
    pub messages: usize,
    /// Its recorded count: the rise in the provider's reported count when it
    /// was added, or its byte bound when the provider reported nothing.
    pub tokens: i64,
    /// True when `tokens` is a byte bound, not the provider's own count.
    pub bounded: bool,
}

/// Where the mandatory part sits in a history: `system_len` leading system
/// messages and the current task at `task_index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub system_len: usize,
    pub task_index: usize,
}

/// Per-run ledger of what the provider reported and what was added since.
#[derive(Debug, Clone, Default)]
pub struct TokenLedger {
    framing: Framing,
    /// `P`: the mandatory part's count (system prompt, tools, current task).
    mandatory: Option<i64>,
    /// Serialized tool schemas' bytes: part of `P`, whichever way `P` is counted.
    tools_bytes: i64,
    /// The most `tools_bytes` that `mandatory` counts.
    mandatory_tools_bytes: i64,
    /// Recorded entries of the messages after the mandatory part.
    entries: Vec<Entry>,
    /// Last provider-reported prompt count and the history length it covered.
    last_reported: Option<i64>,
    last_len: usize,
    /// First request after a compaction: the computed upper bound stands in
    /// until the provider's count replaces it.
    after_compaction: Option<i64>,
    /// Consecutive requests the provider reported no prompt tokens for.
    missing_streak: u32,
    usage_missing_warned: bool,
}

/// Requests in a row without reported usage that raise `usage_missing`.
pub const USAGE_MISSING_STREAK: u32 = 2;

impl TokenLedger {
    pub fn new(framing: Framing) -> Self {
        Self {
            framing,
            ..Default::default()
        }
    }

    pub fn framing(&self) -> &Framing {
        &self.framing
    }

    pub fn set_framing(&mut self, framing: Framing) {
        self.framing = framing;
    }

    /// The bytes of the tool schemas the run sends with every request. `P` counts them when
    /// it rests on bytes (a run that starts with caller history, a provider without usage).
    ///
    /// Tools a run gets later (the archive reader after its first compaction) are in no count the
    /// provider has reported yet: their bytes are added to those counts.
    pub(crate) fn set_tools_bytes(&mut self, bytes: i64) {
        let bytes = bytes.max(0);
        let added = (bytes - self.tools_bytes).max(0);
        for count in [&mut self.last_reported, &mut self.after_compaction] {
            *count = count.map(|count| count + added);
        }
        self.tools_bytes = bytes;
        let added = (bytes - self.mandatory_tools_bytes).max(0);
        self.mandatory = self.mandatory.map(|count| count + added);
        self.mandatory_tools_bytes += added;
    }

    /// `P`, once known.
    pub fn mandatory(&self) -> Option<i64> {
        self.mandatory
    }

    /// `P`, or before the provider has counted it (the first request failed) its upper bound:
    /// the system prompt and the task by bytes plus the tool schemas' bytes.
    pub(crate) fn mandatory_or_bound(&self, history: &[ChatMessage], layout: Layout) -> i64 {
        self.mandatory.unwrap_or_else(|| {
            messages_upper_bound(
                history.get(..layout.system_len).unwrap_or_default(),
                &self.framing,
            ) + history
                .get(layout.task_index)
                .map_or(0, |task| message_upper_bound(task, &self.framing))
                + self.tools_bytes
        })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn last_reported(&self) -> Option<i64> {
        self.last_reported
    }

    /// True once the provider has reported a prompt count in this run.
    pub fn has_reported(&self) -> bool {
        self.last_reported.is_some() || self.after_compaction.is_some()
    }

    /// Record a request that was just answered. `history` is the message list
    /// that was sent; `layout` says where the mandatory part (system prompt and
    /// current task) sits in it. Returns true when `usage_missing` should be
    /// raised now.
    pub fn observe(
        &mut self,
        history: &[ChatMessage],
        layout: Layout,
        reported_prompt: Option<u64>,
    ) -> bool {
        let reported = reported_prompt.filter(|n| *n > 0).map(|n| n as i64);
        let first = self.last_reported.is_none()
            && self.last_len == 0
            && self.after_compaction.is_none()
            && self.entries.is_empty();
        let mut raise = false;
        if first {
            // Caller history before the task stays compactable: one bounded
            // entry per message; P is the system prompt and the task only.
            let has_caller_history = layout.task_index > layout.system_len;
            let mut bound = 0;
            for (i, m) in history.iter().enumerate() {
                if i < layout.system_len || i == layout.task_index {
                    bound += message_upper_bound(m, &self.framing);
                } else if i < layout.task_index {
                    self.entries.push(Entry {
                        messages: 1,
                        tokens: message_upper_bound(m, &self.framing),
                        bounded: true,
                    });
                }
            }
            bound += self.tools_bytes;
            if self.mandatory.is_none() {
                self.mandatory = Some(match reported {
                    Some(total)
                        if !has_caller_history && history.len() == layout.task_index + 1 =>
                    {
                        total
                    }
                    // Caller history came with the first request: the provider's count covers it
                    // too, so `P` is its share by bytes, with a quarter on top (bytes are not
                    // spread evenly over tokens), and never above either bound.
                    Some(total) => {
                        let all = messages_upper_bound(history, &self.framing) + self.tools_bytes;
                        let share = (total as f64 * bound as f64 / all.max(1) as f64 * 1.25).ceil();
                        (share as i64).min(total).min(bound)
                    }
                    None => bound,
                });
            }
            let from = (layout.task_index + 1).min(history.len());
            if from < history.len() {
                self.entries.push(Entry {
                    messages: history.len() - from,
                    tokens: messages_upper_bound(&history[from..], &self.framing),
                    bounded: true,
                });
            }
        } else if self.last_len < history.len() {
            let added = &history[self.last_len..];
            let base = self.last_reported.or(self.after_compaction);
            let (tokens, bounded) = match (reported, base) {
                (Some(total), Some(base)) => ((total - base).max(0), false),
                _ => (messages_upper_bound(added, &self.framing), true),
            };
            self.entries.push(Entry {
                messages: added.len(),
                tokens,
                bounded,
            });
        }
        match reported {
            Some(total) => {
                self.missing_streak = 0;
                self.last_reported = Some(total);
            }
            None => {
                self.missing_streak += 1;
                if self.missing_streak >= USAGE_MISSING_STREAK && !self.usage_missing_warned {
                    self.usage_missing_warned = true;
                    raise = true;
                }
            }
        }
        self.after_compaction = None;
        self.last_len = history.len();
        raise
    }

    /// Take in a finished conversation that no request of this ledger has carried. `reported` is
    /// what the provider counted for it (its last request and the reply to that), when it did:
    /// the count is spread over the messages by their bytes. Without it everything counts by
    /// bytes. Each reply after the task is a turn of its own, with its tool results.
    pub(crate) fn begin_with(
        &mut self,
        history: &[ChatMessage],
        layout: Layout,
        reported: Option<u64>,
    ) {
        let all = messages_upper_bound(history, &self.framing) + self.tools_bytes;
        let reported = reported
            .and_then(|n| i64::try_from(n).ok())
            .filter(|n| *n > 0)
            .map(|n| n.min(all));
        let share = |bytes: i64| match reported {
            Some(n) => (bytes as f64 * n as f64 / all.max(1) as f64).ceil() as i64,
            None => bytes,
        };
        self.entries.clear();
        for (index, message) in history.iter().enumerate().skip(layout.system_len) {
            if index == layout.task_index {
                continue;
            }
            let tokens = share(message_upper_bound(message, &self.framing));
            match self.entries.last_mut() {
                Some(turn) if index > layout.task_index + 1 && message.role != "assistant" => {
                    turn.messages += 1;
                    turn.tokens += tokens;
                }
                _ => self.entries.push(Entry {
                    messages: 1,
                    tokens,
                    bounded: reported.is_none(),
                }),
            }
        }
        self.mandatory = None;
        self.mandatory = Some(share(self.mandatory_or_bound(history, layout)));
        self.after_compaction = None;
        self.last_reported = reported;
        self.last_len = history.len();
    }

    /// The count `C` of the request that would be sent now with `history`.
    pub fn current(&self, history: &[ChatMessage]) -> Count {
        if let Some(c) = self.after_compaction {
            let extra = self.added_since(history);
            return Count {
                tokens: c + extra.0,
                kind: self.kind_with(&history[self.last_len.min(history.len())..], false),
            };
        }
        match self.last_reported {
            Some(reported) => {
                let (extra, _) = self.added_since(history);
                // A provider that stopped reporting counts every request from
                // its bytes.
                if self.missing_streak > 0 {
                    return self.whole_request(history);
                }
                Count {
                    tokens: reported + extra,
                    kind: self.kind_with(&history[self.last_len.min(history.len())..], false),
                }
            }
            None => self.whole_request(history),
        }
    }

    fn added_since(&self, history: &[ChatMessage]) -> (i64, usize) {
        let from = self.last_len.min(history.len());
        let added = &history[from..];
        (messages_upper_bound(added, &self.framing), added.len())
    }

    fn kind_with(&self, added: &[ChatMessage], estimate: bool) -> CountKind {
        if estimate {
            CountKind::Estimate
        } else {
            kind_for(added, &self.framing)
        }
    }

    /// Whole-request byte count (provider reports no prompt tokens): text bytes
    /// plus framing and image figures, marked an estimate.
    fn whole_request(&self, history: &[ChatMessage]) -> Count {
        let tools = 0; // tool schemas are added by the caller via `with_tools`
        Count {
            tokens: messages_upper_bound(history, &self.framing) + tools,
            kind: CountKind::Estimate,
        }
    }

    /// `current` plus the serialized tool schemas' bytes when the count rests on
    /// a byte total instead of a reported count.
    pub fn current_with_tools(&self, history: &[ChatMessage], tools_bytes: i64) -> Count {
        let c = self.current(history);
        if self.last_reported.is_none() && self.after_compaction.is_none()
            || self.missing_streak > 0
        {
            Count {
                tokens: c.tokens + tools_bytes.max(0),
                kind: CountKind::Estimate,
            }
        } else {
            c
        }
    }

    /// `(start, end, tokens)` of every entry as message ranges of a history
    /// with this layout (the task message itself belongs to no entry).
    pub fn ranges(&self, layout: Layout) -> Vec<(usize, usize, i64)> {
        let mut out = Vec::new();
        let mut at = layout.system_len;
        for e in &self.entries {
            if at == layout.task_index {
                at += 1;
            }
            out.push((at, at + e.messages, e.tokens));
            at += e.messages;
        }
        out
    }

    /// Rebuild after a compaction. `p` is `P` ([`Self::mandatory_or_bound`]), `kept` are the
    /// kept turns' entries (their recorded counts), `summary_bytes` the summary message's UTF-8
    /// bytes. The request's `C` is `P` plus each kept turn's count plus the framing margin plus
    /// the summary's bytes, as the compaction counted it; the provider's count replaces it after
    /// that request.
    pub fn rebuild_after_compaction(
        &mut self,
        history_len: usize,
        p: i64,
        kept: Vec<Entry>,
        summary_bytes: i64,
    ) -> i64 {
        let margin = self.framing.per_message;
        let kept_tokens: i64 = kept.iter().map(|e| e.tokens + margin).sum();
        let summary = summary_bytes + self.framing.per_message;
        let c = p + kept_tokens + summary;
        let mut entries = vec![Entry {
            messages: 1,
            tokens: summary,
            bounded: true,
        }];
        entries.extend(kept);
        self.entries = entries;
        self.last_reported = None;
        self.after_compaction = Some(c);
        self.last_len = history_len;
        self.missing_streak = 0;
        c
    }

    /// Total recorded tokens of the entries.
    pub fn recorded_total(&self) -> i64 {
        self.entries.iter().map(|e| e.tokens).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAY: Layout = Layout {
        system_len: 1,
        task_index: 1,
    };

    fn msg(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: vec![crate::types::MessagePart::text(text)],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    #[test]
    fn a_finished_conversation_is_counted_as_its_provider_did_and_by_bytes_without_that() {
        let history = vec![
            msg("system", "SYSTEM"),
            msg("user", "task"),
            msg("assistant", &"a".repeat(3_000)),
            msg("tool", &"t".repeat(1_000)),
            msg("assistant", "done"),
        ];
        let framing = Framing::verified(4, 1_600);
        let mut ledger = TokenLedger::new(framing);
        ledger.begin_with(&history, LAY, Some(1_000));
        assert_eq!(ledger.current(&history).tokens, 1_000);
        let mut ledger = TokenLedger::new(framing);
        ledger.begin_with(&history, LAY, None);
        let bytes = messages_upper_bound(&history, &framing);
        assert_eq!(ledger.current(&history).tokens, bytes);
        // a count above the bytes is of another conversation
        ledger.begin_with(&history, LAY, Some(1_000_000));
        assert_eq!(ledger.current(&history).tokens, bytes);
    }

    #[test]
    fn text_counts_as_utf8_bytes_with_framing() {
        let f = Framing::verified(4, 1_600);
        // "héllo" is 6 UTF-8 bytes.
        assert_eq!(message_upper_bound(&msg("user", "héllo"), &f), 6 + 4);
    }

    #[test]
    fn first_request_reported_count_is_p() {
        let mut l = TokenLedger::new(Framing::verified(4, 1_600));
        let h = vec![msg("system", "sys"), msg("user", "task")];
        assert!(!l.observe(&h, LAY, Some(7_500)));
        assert_eq!(l.mandatory(), Some(7_500));
        // Append a turn: C = reported + bound of the additions.
        let mut h2 = h.clone();
        h2.push(msg("assistant", "abcd"));
        h2.push(msg("tool", "efghij"));
        let c = l.current(&h2);
        assert_eq!(c.tokens, 7_500 + (4 + 4) + (6 + 4));
        assert_eq!(c.kind, CountKind::UpperBound);
    }

    #[test]
    fn unknown_provider_marks_estimate() {
        let mut l = TokenLedger::new(Framing::ESTIMATE);
        let h = vec![msg("system", "s"), msg("user", "t")];
        l.observe(&h, LAY, Some(100));
        let mut h2 = h.clone();
        h2.push(msg("assistant", "x"));
        let c = l.current(&h2);
        assert_eq!(c.tokens, 100 + 1 + 32);
        assert_eq!(c.kind, CountKind::Estimate);
    }

    #[test]
    fn rise_in_reported_count_is_the_turn_count() {
        let mut l = TokenLedger::new(Framing::verified(4, 1_600));
        let mut h = vec![msg("system", "sys"), msg("user", "task")];
        l.observe(&h, LAY, Some(1_000));
        h.push(msg("assistant", "a"));
        h.push(msg("tool", "b"));
        l.observe(&h, LAY, Some(1_900));
        h.push(msg("assistant", "c"));
        h.push(msg("tool", "d"));
        l.observe(&h, LAY, Some(2_500));
        let e = l.entries();
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].messages, e[0].tokens), (2, 900));
        assert_eq!((e[1].messages, e[1].tokens), (2, 600));
        assert!(!e[0].bounded);
    }

    #[test]
    fn missing_usage_counts_whole_request_and_warns_once() {
        let mut l = TokenLedger::new(Framing::verified(4, 1_600));
        let mut h = vec![msg("system", "sys"), msg("user", "task")];
        assert!(!l.observe(&h, LAY, None));
        h.push(msg("assistant", "aaaa"));
        assert!(l.observe(&h, LAY, None));
        h.push(msg("assistant", "bbbb"));
        assert!(!l.observe(&h, LAY, None));
        let c = l.current(&h);
        assert_eq!(c.kind, CountKind::Estimate);
        assert_eq!(c.tokens, messages_upper_bound(&h, l.framing()));
    }

    #[test]
    fn caller_history_p_counts_the_tools() {
        let mut l = TokenLedger::new(Framing::verified(4, 1_600));
        l.set_tools_bytes(900);
        let h = vec![
            msg("system", "sys"),
            msg("user", "old question"),
            msg("user", "task"),
        ];
        l.observe(
            &h,
            Layout {
                system_len: 1,
                task_index: 2,
            },
            Some(500),
        );
        // system (3 + 4) + task (4 + 4) + the tool schemas' bytes are nearly the whole request:
        // the provider's own count of it bounds them.
        assert_eq!(l.mandatory(), Some(500));
    }

    #[test]
    fn caller_history_p_is_its_share_of_the_providers_count() {
        let mut l = TokenLedger::new(Framing::verified(0, 0));
        l.set_tools_bytes(8_000);
        // 12,000 bytes of system prompt, tools and task in a request of 40,000 bytes that the
        // provider counted as 10,000 tokens: 3,000 tokens and a quarter, not 12,000.
        let h = vec![
            msg("system", &"s".repeat(3_000)),
            msg("user", &"h".repeat(28_000)),
            msg("user", &"t".repeat(1_000)),
        ];
        l.observe(
            &h,
            Layout {
                system_len: 1,
                task_index: 2,
            },
            Some(10_000),
        );
        assert_eq!(l.mandatory(), Some(3_750));
    }

    #[test]
    fn caller_history_p_is_a_byte_bound() {
        let mut l = TokenLedger::new(Framing::verified(4, 1_600));
        let h = vec![
            msg("system", "sys"),
            msg("user", "old question"),
            msg("assistant", "old answer"),
            msg("user", "task"),
        ];
        // Mandatory = system + task would not be contiguous; the loop passes the
        // leading mandatory slice. Here: system only is mandatory.
        l.observe(
            &h,
            Layout {
                system_len: 1,
                task_index: 3,
            },
            Some(500),
        );
        // P = system (3 + 4) + task (4 + 4), caller history stays compactable.
        assert_eq!(l.mandatory(), Some(7 + 8));
        assert_eq!(l.entries().len(), 2);
        assert_eq!(
            l.ranges(Layout {
                system_len: 1,
                task_index: 3
            }),
            vec![(1, 2, 12 + 4), (2, 3, 10 + 4)]
        );
        assert!(l.entries().iter().all(|e| e.bounded));
    }

    #[test]
    fn tools_added_during_a_run_are_counted_until_the_provider_reports_them() {
        let layout = Layout {
            system_len: 0,
            task_index: 0,
        };
        let history = [ChatMessage::user("task")];
        let mut ledger = TokenLedger::new(Framing::verified(4, 1_600));
        ledger.set_tools_bytes(500);
        assert_eq!(ledger.mandatory(), None);
        ledger.observe(&history, layout, Some(100));
        ledger.set_tools_bytes(500);
        assert_eq!(ledger.current(&history).tokens, 100);
        ledger.set_tools_bytes(1_200);
        assert_eq!(ledger.current(&history).tokens, 800);
        assert_eq!(ledger.mandatory(), Some(800));
        // The provider's count of the next request holds them.
        ledger.observe(&history, layout, Some(300));
        ledger.set_tools_bytes(1_200);
        assert_eq!(ledger.current(&history).tokens, 300);
        // Left out and back again: `P` counted them already, the last request did not.
        ledger.set_tools_bytes(500);
        ledger.set_tools_bytes(1_200);
        assert_eq!(ledger.current(&history).tokens, 1_000);
        assert_eq!(ledger.mandatory(), Some(800));
    }

    #[test]
    fn rebuild_after_compaction_bound() {
        let f = Framing::verified(4, 1_600);
        let mut l = TokenLedger::new(f);
        let h = vec![msg("system", "sys"), msg("user", "task")];
        l.observe(&h, LAY, Some(1_000));
        let kept = vec![
            Entry {
                messages: 2,
                tokens: 300,
                bounded: false,
            },
            Entry {
                messages: 2,
                tokens: 200,
                bounded: false,
            },
        ];
        let c = l.rebuild_after_compaction(6, l.mandatory_or_bound(&h, LAY), kept, 40);
        // P + (300+4) + (200+4) + (40+4)
        assert_eq!(c, 1_000 + 304 + 204 + 44);
        let h2 = vec![msg("system", "sys"); 6];
        assert_eq!(l.current(&h2).tokens, c);
        // The provider's count replaces it.
        l.observe(&h2, LAY, Some(1_400));
        assert_eq!(l.last_reported(), Some(1_400));
    }
}

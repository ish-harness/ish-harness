//! The loop's per-run window state: the token ledger, the trigger, the reply
//! limit and compaction, tied together. Pure apart from the
//! summarizer passed to [`WindowRuntime::compact`].

use crate::compaction::{self, CompactionError, CompactionInput, CompactionOutcome, Summarizer};
use crate::config::{ModelLimits, RunnerConfig};
use crate::counting::{Count, CountKind, Layout, TokenLedger};
use crate::errors::CoreRunnerError;
use crate::types::{ChatMessage, Warning};
use crate::window::{
    self, CeilingState, ProviderFacts, ReplyLimitDecision, RequestKind, WindowParams,
};

/// Most images a history may hold before a compaction runs.
pub const MAX_HISTORY_IMAGES: usize = 20;
/// The least text, in bytes, a compaction a user asks for has to work on: a summary of less is
/// no shorter.
const MIN_REQUEST_BYTES: i64 = 2_048;
/// Most image bytes a history may hold before a compaction runs.
pub const MAX_HISTORY_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

pub fn image_count(history: &[ChatMessage]) -> usize {
    history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter(|p| matches!(p, crate::types::MessagePart::Image { .. }))
        .count()
}

/// Whether the history holds more than 20 images or more than 20 MB of image data.
pub fn images_over_limit(history: &[ChatMessage]) -> bool {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for message in history {
        for part in &message.content {
            if let crate::types::MessagePart::Image { data, .. } = part {
                count += 1;
                bytes += (data.len() as u64 / 4) * 3;
            }
        }
    }
    count > MAX_HISTORY_IMAGES || bytes > MAX_HISTORY_IMAGE_BYTES
}

pub struct WindowRuntime {
    pub ledger: TokenLedger,
    pub layout: Option<Layout>,
    pub params: WindowParams,
    ceiling: CeilingState,
    limits: ModelLimits,
    compaction_enabled: bool,
    after_compaction: bool,
    started: bool,
    tools_bytes: i64,
    pub compactions: usize,
    /// Images the history held right after the last compaction: only more
    /// images than that trigger another image compaction.
    image_floor: usize,
    /// The user asked for the compaction, with these wishes ([`CompactionInput::request`]).
    request: Option<String>,
}

impl WindowRuntime {
    pub fn new(config: &RunnerConfig) -> Self {
        Self::with_limits(
            config,
            config.context_window_tokens.map(|v| v as u64),
            config.context_max_output_tokens.map(|v| v as u64),
            config.model_limits,
        )
    }

    /// W, L and the model's counting facts as resolved for this run (the
    /// caller's settings first, then the model's limits table).
    pub fn with_limits(
        config: &RunnerConfig,
        window: Option<u64>,
        reply_limit: Option<u64>,
        limits: ModelLimits,
    ) -> Self {
        Self {
            ledger: TokenLedger::new(limits.framing),
            layout: None,
            params: WindowParams::new(
                window,
                reply_limit,
                config.compaction_ceiling.map(|v| v as u64),
            ),
            ceiling: CeilingState::default(),
            limits,
            compaction_enabled: config.compaction,
            after_compaction: false,
            started: false,
            tools_bytes: 0,
            compactions: 0,
            image_floor: 0,
            request: None,
        }
    }

    /// Prepare for the one compaction a user asked for, of a conversation no run is working on.
    /// `false`: there is nothing in it a summary would make shorter.
    pub(crate) fn begin_request(
        &mut self,
        history: &[ChatMessage],
        reported: Option<u64>,
        wishes: Option<&str>,
    ) -> bool {
        self.start(history, &[]);
        let Some(layout) = self.layout else {
            return false;
        };
        self.ledger.begin_with(history, layout, reported);
        self.request = Some(wishes.unwrap_or_default().to_string());
        let text: i64 = history
            .iter()
            .enumerate()
            .skip(layout.system_len)
            .filter(|(index, message)| {
                *index != layout.task_index && !compaction::is_compaction_message(message)
            })
            .map(|(_, message)| {
                crate::counting::message_text_bytes(message)
                    + crate::counting::message_image_count(message) * MIN_REQUEST_BYTES
            })
            .sum();
        text >= MIN_REQUEST_BYTES
    }

    /// A hook put `new` in the place of `old`. Messages added after the old ones leave the ledger
    /// as it is; anything else moves what its positions name, so the task is found again and the
    /// ledger is built from `new`.
    pub(crate) fn history_replaced(&mut self, old: &[ChatMessage], new: &[ChatMessage]) {
        let Some(layout) = self.layout else {
            return;
        };
        if new.starts_with(old) {
            return;
        }
        // What the provider counted, scaled to the new size and a quarter on top (bytes are not
        // spread evenly over tokens), never above the byte bound.
        let reported = self.ledger.has_reported().then(|| {
            let bound = |history: &[ChatMessage]| {
                crate::counting::messages_upper_bound(history, self.ledger.framing())
                    + self.tools_bytes
            };
            let new_bound = bound(new);
            let share = new_bound as f64 / bound(old).max(1) as f64;
            let estimate = (self.count(old).tokens as f64 * share * 1.25).ceil() as i64;
            estimate.min(new_bound).max(1) as u64
        });
        let system_len = usize::from(new.first().is_some_and(|m| m.role == "system"));
        let task_index = old
            .get(layout.task_index)
            .and_then(|task| new.iter().rposition(|message| message == task))
            .or_else(|| compaction::last_user_message(new))
            .or_else(|| new.iter().rposition(|m| m.role == "user"))
            .filter(|index| *index >= system_len);
        self.layout = task_index.map(|task_index| Layout {
            system_len,
            task_index,
        });
        match self.layout {
            Some(layout) if self.ledger.has_reported() || !self.ledger.entries().is_empty() => {
                self.ledger.begin_with(new, layout, reported);
            }
            _ => {}
        }
    }

    pub fn set_tools_bytes(&mut self, bytes: i64) {
        self.tools_bytes = bytes;
        self.ledger.set_tools_bytes(bytes);
    }

    /// Whether there is anything to compact: a message besides the system prompt and the task,
    /// either caller history before the task or turns after it. A history of only the
    /// mandatory part has nothing a summary or an archive could remove.
    pub(crate) fn has_compactable(&self, history: &[ChatMessage]) -> bool {
        match self.layout {
            Some(layout) => history.len() > layout.system_len + 1,
            None => false,
        }
    }

    /// Locate the mandatory part and raise the start-of-run warnings
    /// (`small_window`, `ceiling_unattainable`).
    pub fn start(
        &mut self,
        history: &[ChatMessage],
        user_prompt: &[crate::types::MessagePart],
    ) -> Vec<Warning> {
        let mut warnings = Vec::new();
        if self.started {
            return warnings;
        }
        self.started = true;
        let system_len = usize::from(history.first().is_some_and(|m| m.role == "system"));
        let task_index = (!user_prompt.is_empty())
            .then(|| {
                history
                    .iter()
                    .rposition(|m| m.role == "user" && m.content == user_prompt)
            })
            .flatten()
            .or_else(|| compaction::last_user_message(history))
            .or_else(|| history.iter().rposition(|m| m.role == "user"));
        self.layout = task_index
            .filter(|i| *i >= system_len)
            .map(|task_index| Layout {
                system_len,
                task_index,
            });
        if self.params.small_window() && self.compaction_enabled {
            warnings.push(Warning::new(
                "small_window",
                format!(
                    "the context window ({} tokens) is below 16,384: no compaction trigger, overflow recovery only",
                    self.params.window.unwrap_or(0)
                ),
            ));
        }
        if let (Some(layout), Some(k)) = (self.layout, self.params.ceiling) {
            // P at the start is the byte bound of system prompt and task.
            let framing = *self.ledger.framing();
            let mut p = crate::counting::message_upper_bound(&history[layout.task_index], &framing);
            p += crate::counting::messages_upper_bound(&history[..layout.system_len], &framing);
            p += self.tools_bytes;
            if self.ceiling.check_start(Some(k), p) {
                warnings.push(ceiling_warning(k));
            }
        }
        warnings
    }

    pub fn trigger(&self) -> Option<i64> {
        if !self.compaction_enabled {
            return None;
        }
        self.params.trigger(self.ceiling.active())
    }

    /// `C` of the request that would be sent with `history`.
    pub fn count(&self, history: &[ChatMessage]) -> Count {
        self.ledger.current_with_tools(history, self.tools_bytes)
    }

    /// The trigger check. The first request of a run has no provider count yet, only bytes (an
    /// upper bound three to four times the tokens): it is compacted when even a low estimate of
    /// it, four bytes a token, reaches the trigger, and only when there is caller history to
    /// compact (a mandatory part larger than the window fails at the provider).
    pub fn due(&self, history: &[ChatMessage]) -> bool {
        let Some(layout) = self.layout else {
            return false;
        };
        if !self.ledger.has_reported() && self.ledger.entries().is_empty() {
            let has_caller_history = layout.task_index > layout.system_len;
            return has_caller_history
                && self
                    .trigger()
                    .is_some_and(|t| self.count(history).tokens / 4 >= t);
        }
        // Images: more than 20, or more than 20 MB of image data, compact as a
        // trigger of their own (no image is ever replaced in place, A.7).
        if self.compaction_enabled
            && images_over_limit(history)
            && image_count(history) > self.image_floor
        {
            return true;
        }
        match self.trigger() {
            Some(t) => self.count(history).tokens >= t,
            None => false,
        }
    }

    /// What the model layer needs to apply A.4 to the next request.
    pub fn request_values(&self, history: &[ChatMessage]) -> crate::model_adapter::RequestValues {
        let count = self.count(history);
        crate::model_adapter::RequestValues {
            reply_limit: self.params.reply_limit.and_then(|l| u32::try_from(l).ok()),
            window: self.params.window.and_then(|w| u64::try_from(w).ok()),
            prompt_tokens: count.tokens.max(0) as u64,
            reported: self.ledger.has_reported(),
            first_request: self.request_kind() == RequestKind::First,
            trigger: self.trigger().and_then(|t| u64::try_from(t).ok()),
        }
    }

    /// The `context_overflow` error of a request with `history`, naming the sizes it was decided
    /// on: the request, its part that no compaction can remove, and the window.
    pub(crate) fn overflow(&self, history: &[ChatMessage], reason: &str) -> CoreRunnerError {
        let count = self.count(history);
        // The counts are bounds, or estimates where the provider's framing is not known.
        let word = match count.kind {
            CountKind::UpperBound => "at most",
            CountKind::Estimate => "about",
        };
        let mandatory = self.layout.map_or(String::new(), |layout| {
            let mandatory = self
                .ledger
                .mandatory_or_bound(history, layout)
                .min(count.tokens);
            format!(", of which the system prompt, tools and task are {word} {mandatory} tokens")
        });
        let window = match self.params.window {
            Some(window) => format!("the context window is {window} tokens"),
            None => "the context window of this model is not known".to_string(),
        };
        let reply = match self.params.reply_limit {
            Some(limit) => format!(", the reply limit {limit} tokens"),
            None => String::new(),
        };
        CoreRunnerError::ContextOverflow(format!(
            "{reason} (the request is {word} {} tokens{mandatory}; {window}{reply})",
            count.tokens
        ))
    }

    pub fn request_kind(&self) -> RequestKind {
        if self.after_compaction {
            RequestKind::AfterCompaction
        } else if self.ledger.has_reported() || !self.ledger.entries().is_empty() {
            RequestKind::Later
        } else {
            RequestKind::First
        }
    }

    /// A.4 for the next request.
    pub fn reply_limit(&self, history: &[ChatMessage]) -> ReplyLimitDecision {
        window::reply_limit_for_request(
            &self.params,
            ProviderFacts {
                requires_reply_limit: self.limits.requires_reply_limit,
            },
            self.request_kind(),
            self.count(history).tokens,
        )
    }

    /// Record a finished request. Returns the `usage_missing` warning when the
    /// provider repeatedly reports no usage.
    pub fn observe(&mut self, history: &[ChatMessage], prompt_tokens: u64) -> Option<Warning> {
        let layout = self.layout.unwrap_or(Layout {
            system_len: 0,
            task_index: 0,
        });
        let missing = self
            .ledger
            .observe(history, layout, Some(prompt_tokens).filter(|n| *n > 0));
        self.after_compaction = false;
        missing.then(|| {
            Warning::new(
                "usage_missing",
                "the provider reports no prompt tokens: every request is counted from its full byte size, which can bring compaction earlier",
            )
        })
    }

    /// Compact `history`. `failed_count` is the failed request's `C` after an
    /// overflow error; `deterministic_only` skips the summary call.
    pub async fn compact(
        &mut self,
        history: Vec<ChatMessage>,
        summarizer: &dyn Summarizer,
        failed_count: Option<i64>,
        deterministic_only: bool,
    ) -> Result<(Vec<ChatMessage>, CompactionOutcome, Vec<Warning>), CompactionError> {
        let layout = self.layout.ok_or_else(|| {
            CompactionError::ContextOverflow("the history holds no task to keep".into())
        })?;
        let current = self.count(&history).tokens;
        let outcome = compaction::compact(
            CompactionInput {
                history: &history,
                layout,
                window: self.params,
                ceiling_active: self.ceiling.active(),
                trigger: self.trigger(),
                failed_count,
                current_count: failed_count.unwrap_or(current),
                tools_bytes: self.tools_bytes,
                thinking_budget: self.limits.summary_thinking_budget as i64,
                deterministic_only,
                request: self.request.as_deref(),
            },
            &self.ledger,
            summarizer,
        )
        .await?;
        let mut warnings = outcome.warnings.clone();
        let summary_bytes = outcome
            .history
            .get(outcome.layout.task_index + 1)
            .map_or(0, crate::counting::message_text_bytes);
        // The new prefix's ledger.
        let p = self
            .ledger
            .mandatory_or_bound(&outcome.history, outcome.layout);
        let c = self.ledger.rebuild_after_compaction(
            outcome.history.len(),
            p,
            outcome.kept_entries.clone(),
            summary_bytes,
        );
        self.layout = Some(outcome.layout);
        self.after_compaction = true;
        self.compactions += 1;
        self.image_floor = image_count(&outcome.history);
        if self.ceiling.check_after_compaction(self.params.ceiling, c) {
            warnings.push(ceiling_warning(self.params.ceiling.unwrap_or(0)));
        }
        Ok((outcome.history.clone(), outcome, warnings))
    }

    /// After a compaction: the room is still too small for the reply limit.
    /// Drop the oldest kept turn; false when none is left to drop.
    pub fn drop_oldest_kept_turn(&mut self, history: &mut Vec<ChatMessage>) -> bool {
        let Some(layout) = self.layout else {
            return false;
        };
        let ranges = self.ledger.ranges(layout);
        // entry 0 is the summary; the oldest kept turn is entry 1
        let Some(&(start, end, _)) = ranges.get(1) else {
            return false;
        };
        let end = end.min(history.len());
        if start >= end {
            return false;
        }
        history.drain(start..end);
        let framing = *self.ledger.framing();
        let mut entries = self.ledger.entries().to_vec();
        entries.remove(1);
        let kept: Vec<crate::counting::Entry> = entries.split_off(1);
        let summary_bytes = history
            .get(layout.task_index + 1)
            .map_or(0, crate::counting::message_text_bytes);
        let _ = framing;
        let p = self.ledger.mandatory_or_bound(history, layout);
        self.ledger
            .rebuild_after_compaction(history.len(), p, kept, summary_bytes);
        self.after_compaction = true;
        true
    }
}

fn ceiling_warning(k: i64) -> Warning {
    Warning::new(
        "ceiling_unattainable",
        format!("the compaction ceiling of {k} tokens cannot be met for this run; only the window trigger applies"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{SummaryCall, SummaryReply};
    use async_trait::async_trait;

    struct Ok1;
    #[async_trait]
    impl Summarizer for Ok1 {
        async fn summarize(&self, _c: SummaryCall) -> SummaryReply {
            SummaryReply {
                text: Ok("sum".into()),
                usage: None,
                failed_attempts: Vec::new(),
            }
        }
    }

    fn m(role: &str, t: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: vec![crate::types::MessagePart::text(t)],
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    fn config(w: usize, l: usize, ceiling: Option<usize>) -> RunnerConfig {
        let mut c = RunnerConfig {
            context_window_tokens: Some(w),
            ..RunnerConfig::default()
        };
        c.context_max_output_tokens = Some(l);
        c.compaction_ceiling = ceiling;
        c.model_limits.framing = crate::counting::Framing::verified(4, 1_600);
        c
    }

    #[test]
    fn first_request_has_no_trigger_check_and_c_at_t_minus_1_is_not_due() {
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        let mut h = vec![m("system", "S"), m("user", "task")];
        assert!(w.start(&h, &crate::prompt_parts("task")).is_empty());
        assert!(!w.due(&h)); // first request
        assert_eq!(w.request_kind(), RequestKind::First);
        w.observe(&h, 7_500);
        h.push(m("assistant", "a"));
        h.push(m("tool", "b"));
        w.observe(&h, 27_647 - 13); // C = reported + additions below stays under T = 27,648
        let count = w.count(&h).tokens;
        assert!(count < 27_648, "{count}");
        assert!(!w.due(&h));
        let mut h2 = h.clone();
        h2.push(m("assistant", &"x".repeat(100)));
        assert!(w.due(&h2), "C = {} >= T", w.count(&h2).tokens);
    }

    #[test]
    fn a_first_request_with_a_history_far_over_the_trigger_is_compacted_first() {
        let cfg = config(32_768, 1_024, None);
        let start = |history: &[ChatMessage]| {
            let mut runtime = WindowRuntime::new(&cfg);
            runtime.start(history, &crate::prompt_parts("task"));
            runtime
        };
        let with_caller = |bytes: usize| {
            vec![
                m("system", "sys"),
                m("user", "old"),
                m("assistant", &"x".repeat(bytes)),
                m("user", "task"),
            ]
        };
        // 200,000 bytes are about 50,000 tokens: over the window.
        let large = with_caller(200_000);
        assert!(start(&large).due(&large));
        // 60,000 bytes are about 15,000 tokens: their byte count alone does not compact them.
        let fits = with_caller(60_000);
        assert!(!start(&fits).due(&fits));
        // Nothing but a large mandatory part: there is nothing to compact.
        let mandatory = vec![m("system", &"s".repeat(200_000)), m("user", "task")];
        assert!(!start(&mandatory).due(&mandatory));
    }

    #[test]
    fn only_a_history_beyond_the_system_prompt_and_the_task_can_be_compacted() {
        let config = RunnerConfig::default();
        let mut runtime = WindowRuntime::new(&config);
        let mandatory = vec![m("system", "sys"), m("user", "task")];
        runtime.start(&mandatory, &crate::prompt_parts("task"));
        assert!(!runtime.has_compactable(&mandatory));
        let mut with_turn = mandatory.clone();
        with_turn.push(m("assistant", "a"));
        assert!(runtime.has_compactable(&with_turn));
        // caller history before the task
        let mut runtime = WindowRuntime::new(&config);
        let with_caller = vec![m("system", "sys"), m("user", "old"), m("user", "task")];
        runtime.start(&with_caller, &crate::prompt_parts("task"));
        assert!(runtime.has_compactable(&with_caller));
        // no system prompt
        let mut runtime = WindowRuntime::new(&config);
        let task_only = vec![m("user", "task")];
        runtime.start(&task_only, &crate::prompt_parts("task"));
        assert!(!runtime.has_compactable(&task_only));
    }

    #[test]
    fn small_window_warns_and_never_triggers() {
        let cfg = config(8_192, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        let h = vec![m("system", "S"), m("user", "task")];
        let warnings = w.start(&h, &crate::prompt_parts("task"));
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "small_window");
        assert_eq!(w.trigger(), None);
        // A.4 applies min(L, W/4) on every request
        assert_eq!(w.reply_limit(&h), ReplyLimitDecision::Send(Some(1_024)));
    }

    #[test]
    fn ceiling_unattainable_when_the_mandatory_part_is_larger_than_k() {
        let cfg = config(1_048_576, 8_192, Some(1_000));
        let mut w = WindowRuntime::new(&cfg);
        let h = vec![m("system", &"s".repeat(5_000)), m("user", "task")];
        let warnings = w.start(&h, &crate::prompt_parts("task"));
        assert_eq!(
            warnings
                .iter()
                .filter(|x| x.code == "ceiling_unattainable")
                .count(),
            1
        );
        // only the window trigger applies afterwards
        assert!(w.trigger().unwrap() > 1_000_000 / 2);
    }

    #[tokio::test]
    async fn compaction_rebuilds_the_ledger_and_the_next_request_is_after_compaction() {
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        let mut h = vec![m("system", "S"), m("user", "task")];
        w.start(&h, &crate::prompt_parts("task"));
        w.observe(&h, 1_000);
        let mut total = 1_000;
        for i in 0..27 {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"z".repeat(4_000)));
            total += 1_000;
            w.observe(&h, total);
        }
        assert!(w.due(&h));
        let (new_h, outcome, _) = w.compact(h.clone(), &Ok1, None, false).await.unwrap();
        assert_eq!(
            Some(new_h[1].text()).filter(|t| !t.is_empty()).as_deref(),
            Some("task")
        );
        assert_eq!(w.request_kind(), RequestKind::AfterCompaction);
        let c = w.count(&new_h).tokens;
        assert_eq!(c, outcome.first_request_count);
        assert!(
            !w.due(&new_h),
            "a compaction must not immediately trigger another"
        );
        // a following reply is recorded as a Later request
        w.observe(&new_h, (c + 10) as u64);
        assert_eq!(w.request_kind(), RequestKind::Later);
    }

    #[tokio::test]
    async fn the_next_requests_do_not_trigger_another_compaction() {
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        let mut h = vec![m("system", "S"), m("user", "task")];
        w.start(&h, &crate::prompt_parts("task"));
        w.observe(&h, 1_000);
        let mut total = 1_000;
        for i in 0..27 {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"z".repeat(4_000)));
            total += 1_000;
            w.observe(&h, total);
        }
        let (mut h, outcome, _) = w.compact(h.clone(), &Ok1, None, false).await.unwrap();
        // the run goes on: each request adds a turn and the provider counts it
        let mut reported = outcome.first_request_count;
        let mut requests = 0;
        while !w.due(&h) {
            w.observe(&h, reported as u64);
            h.push(m("assistant", &format!("b{requests}")));
            h.push(m("tool", &"y".repeat(4_000)));
            reported += 1_000;
            requests += 1;
            assert!(requests < 100, "never due again");
        }
        // due again only when the new turns have filled the room the compaction made
        assert!(requests > 5, "{requests} requests");
        assert!(w.count(&h).tokens >= w.trigger().unwrap());
    }

    /// Answers with as many tokens as the call allows, four bytes each, and records the call.
    #[derive(Default)]
    struct Longest(std::sync::Mutex<Vec<(i64, i64)>>);
    #[async_trait]
    impl Summarizer for Longest {
        async fn summarize(&self, call: SummaryCall) -> SummaryReply {
            self.0.lock().unwrap().push((call.text_budget, call.limit));
            SummaryReply {
                text: Ok("sum ".repeat(call.limit as usize)),
                usage: None,
                failed_attempts: Vec::new(),
            }
        }
    }

    /// The largest summary a window allows, on a 32k and on a 128k window: the request after the
    /// compaction does not compact again, and neither does the one after its turn.
    #[tokio::test]
    async fn the_largest_summary_does_not_start_another_compaction() {
        for (window, reply_limit, summary) in [(32_768, 8_192, 1_725), (131_072, 1_024, 4_096)] {
            let cfg = config(window, reply_limit, None);
            let mut w = WindowRuntime::new(&cfg);
            // The mandatory part: 7,500 tokens of system prompt and task.
            let mut h = vec![m("system", &"s".repeat(30_000)), m("user", "task")];
            w.start(&h, &crate::prompt_parts("task"));
            let mut total = 7_500;
            w.observe(&h, total);
            let mut turns = 0;
            while !w.due(&h) {
                h.push(m("assistant", &format!("a{turns}")));
                h.push(m("tool", &"z".repeat(4_000)));
                total += 1_000;
                w.observe(&h, total);
                turns += 1;
                assert!(turns < 200, "never due");
            }
            let longest = Longest::default();
            let (mut h, outcome, _) = w.compact(h, &longest, None, false).await.unwrap();
            assert_eq!(*longest.0.lock().unwrap(), [(summary, summary)], "{window}");
            let written = "sum ".repeat(summary as usize);
            assert!(
                h.iter()
                    .any(|message| message.text().contains(written.trim())),
                "{window}: the summary is kept whole"
            );
            assert_eq!(w.count(&h).tokens, outcome.first_request_count);
            assert!(!w.due(&h), "{window}: {}", outcome.first_request_count);
            // The provider counts that request, and the run adds a turn.
            w.observe(&h, outcome.first_request_count as u64);
            h.push(m("assistant", "b"));
            h.push(m("tool", &"y".repeat(400)));
            assert!(!w.due(&h), "{window}: {}", w.count(&h).tokens);
        }
    }

    /// A caller sees whether a size is a bound or an estimate, also in the error that names it.
    #[test]
    fn count_kind_is_visible_to_callers() {
        for (framing, kind, word) in [
            (
                crate::counting::Framing::verified(4, 1_600),
                CountKind::UpperBound,
                "at most",
            ),
            (
                crate::counting::Framing::ESTIMATE,
                CountKind::Estimate,
                "about",
            ),
        ] {
            let mut cfg = config(32_768, 1_024, None);
            cfg.model_limits.framing = framing;
            let mut w = WindowRuntime::new(&cfg);
            let mut h = vec![m("system", "S"), m("user", "task")];
            w.start(&h, &crate::prompt_parts("task"));
            w.observe(&h, 1_000);
            h.push(m("assistant", "a"));
            let count = w.count(&h);
            assert_eq!(count.kind, kind);
            let error = w.overflow(&h, "full").to_string();
            let named = format!("the request is {word} {} tokens", count.tokens);
            assert!(error.contains(&named), "{error}");
        }
    }

    #[tokio::test]
    async fn a_compaction_before_any_reported_count_still_counts_the_mandatory_part() {
        // The first request failed, so the provider never counted the system prompt, the
        // tools and the task: after the compaction they are counted by their bytes, as the
        // compaction itself counted them.
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        w.set_tools_bytes(2_000);
        let mut h = vec![m("system", &"s".repeat(6_000)), m("user", "task")];
        w.start(&h, &crate::prompt_parts("task"));
        for i in 0..6 {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"z".repeat(4_000)));
        }
        let failed = w.count(&h).tokens;
        let (new_h, outcome, _) = w
            .compact(h.clone(), &Ok1, Some(failed), false)
            .await
            .unwrap();
        let c = w.count(&new_h).tokens;
        assert_eq!(c, outcome.first_request_count);
        assert!(c > 6_000 + 2_000, "{c}");
    }

    #[tokio::test]
    async fn dropping_recent_turns_until_the_reply_limit_fits() {
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        let mut h = vec![m("system", "S"), m("user", "task")];
        w.start(&h, &crate::prompt_parts("task"));
        w.observe(&h, 1_000);
        let mut total = 1_000;
        for i in 0..24 {
            h.push(m("assistant", &format!("a{i}")));
            h.push(m("tool", &"z".repeat(4_000)));
            total += 1_000;
            w.observe(&h, total);
        }
        let (mut new_h, _, _) = w.compact(h, &Ok1, None, false).await.unwrap();
        let before = new_h.len();
        assert!(w.drop_oldest_kept_turn(&mut new_h));
        assert_eq!(new_h.len(), before - 2);
        assert_eq!(
            Some(new_h[1].text()).filter(|t| !t.is_empty()).as_deref(),
            Some("task")
        );
    }

    /// A stub provider whose tokenizer merges tokens across message boundaries: it counts the
    /// whole request as one string, four bytes a token and rounded up once, so no message has a
    /// count of its own and a moved one counts differently beside its new neighbours.
    fn merged_count(history: &[ChatMessage], tools_bytes: i64) -> i64 {
        let bytes: i64 = history
            .iter()
            .map(|message| {
                let calls = message.tool_calls.iter().flatten();
                let calls: usize = calls
                    .map(|c| c.name.len() + c.arguments.to_string().len())
                    .sum();
                crate::counting::message_text_bytes(message) + calls as i64
            })
            .sum();
        (bytes + tools_bytes + 3) / 4
    }

    #[tokio::test]
    async fn c_bounds_a_merging_tokenizers_count_after_each_of_three_compactions() {
        const TOOLS: i64 = 1_001;
        let cfg = config(32_768, 1_024, None);
        let mut w = WindowRuntime::new(&cfg);
        w.set_tools_bytes(TOOLS);
        let mut h = vec![m("system", "Sys"), m("user", "the task!")];
        w.start(&h, &crate::prompt_parts("the task!"));
        w.observe(&h, merged_count(&h, TOOLS) as u64);
        let mut compactions = 0;
        for turn in 0..200 {
            let id = format!("c{turn}");
            let mut reply = m("assistant", &"r".repeat(5 + turn % 4));
            reply.tool_calls = Some(vec![crate::types::ToolCall {
                id: id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({ "path": format!("f{turn}") }),
            }]);
            let mut result = m("tool", &"z".repeat(4_001 + turn % 3));
            result.tool_call_id = Some(id);
            h.push(reply);
            h.push(result);
            if w.due(&h) {
                let before = merged_count(&h, TOOLS);
                let (compacted, outcome, _) =
                    w.compact(h.clone(), &Ok1, None, false).await.unwrap();
                h = compacted;
                compactions += 1;
                let c = w.count(&h).tokens;
                let real = merged_count(&h, TOOLS);
                assert_eq!(c, outcome.first_request_count);
                assert!(
                    c >= real,
                    "compaction {compactions}: C {c} is below the stub's {real}"
                );
                assert!(real < before, "compaction {compactions} made no room");
                assert!(outcome.kept_entries.len() > 1, "no recent turn was kept");
                assert!(!w.due(&h), "compaction {compactions} is due again at once");
                if compactions == 3 {
                    return;
                }
            }
            // The provider's count replaces the bound after the request.
            w.observe(&h, merged_count(&h, TOOLS) as u64);
        }
        panic!("only {compactions} compactions in 200 turns");
    }

    /// The plan of a compaction reserves the thinking budget the provider adds to its summary
    /// calls: the number of `resolved_limits`, which the request is sent with too.
    #[tokio::test]
    async fn a_compaction_plans_with_the_thinking_budget_its_summary_request_is_sent_with() {
        struct Sizes(parking_lot::Mutex<Vec<(i64, i64, i64)>>);
        #[async_trait]
        impl Summarizer for Sizes {
            async fn summarize(&self, call: SummaryCall) -> SummaryReply {
                let sizes = (call.text_budget, call.thinking_budget, call.limit);
                self.0.lock().push(sizes);
                Ok1.summarize(call).await
            }
        }
        let model = crate::models::ProviderModel::new(
            "openai_chat".into(),
            "gpt-4o".into(),
            "http://127.0.0.1:9/v1".into(),
            "test-key".into(),
            None,
        )
        .with_reasoning_effort(Some("high".into()));
        let resolved = crate::models::ModelBackend::resolved_limits(&model);
        assert_eq!(resolved.summary_thinking_budget, 4_096);

        let config = config(128_000, 4_096, None);
        let (window, reply_limit, limits) =
            crate::model_adapter::resolve_limits(&config, &resolved);
        let mut runtime =
            WindowRuntime::with_limits(&config, window, reply_limit.map(u64::from), limits);
        let mut history = vec![m("system", "S"), m("user", "task")];
        runtime.start(&history, &crate::prompt_parts("task"));
        for _ in 0..8 {
            history.push(m("assistant", &"a".repeat(8_000)));
            history.push(m("user", &"b".repeat(8_000)));
        }
        let sizes = Sizes(Default::default());
        runtime.compact(history, &sizes, None, false).await.unwrap();
        let calls = sizes.0.lock().clone();
        assert!(!calls.is_empty());
        for (text, thinking, limit) in calls {
            assert_eq!(thinking, 4_096);
            assert_eq!(limit, text + 4_096);
        }
    }
}

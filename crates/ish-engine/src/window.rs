//! Context-window arithmetic (plan A.4 and A.8).
//!
//! Everything here is pure: signed integer math on token counts, so a caller
//! never subtracts into an unsigned underflow. The loop feeds it the window `W`
//! (caller or model-limits table), the reply limit `L`, the optional fixed
//! ceiling `K` and the current count `C`, and gets back the compaction trigger
//! `T`, the reply limit for one request, and the sizes of a compaction.

/// Smallest window that has a compaction trigger. Below it there is no trigger,
/// only overflow recovery and A.4's `min(L, W/4)` on every request.
pub const MIN_TRIGGER_WINDOW: i64 = 16_384;
/// Room the provider must keep after the request's input (A.4).
pub const REPLY_SLACK: i64 = 4_096;
/// Lower bound of the margin `M`'s second term (`5,120 - R`).
pub const MARGIN_FLOOR: i64 = 5_120;
/// Largest recent-turn share kept after a compaction.
pub const KEPT_TURNS_CAP: i64 = 20_000;
/// Reply limit Anthropic needs when none is known.
pub const ANTHROPIC_DEFAULT_REPLY_LIMIT: i64 = 8_192;
/// Summary text cap and thinking-budget cap of a summary call.
pub const SUMMARY_TEXT_CAP: i64 = 4_096;
pub const SUMMARY_THINKING_CAP: i64 = 4_096;

/// Window parameters of one run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowParams {
    /// Context window `W`.
    pub window: Option<i64>,
    /// Reply limit `L` (caller, else the model-limits table).
    pub reply_limit: Option<i64>,
    /// Optional fixed ceiling `K` (`compaction_ceiling`).
    pub ceiling: Option<i64>,
}

/// Why a window has no trigger, or why a ceiling was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowNote {
    /// `warning {small_window}`: a window below 16,384 gets no trigger.
    SmallWindow,
}

impl WindowParams {
    pub fn new(window: Option<u64>, reply_limit: Option<u64>, ceiling: Option<u64>) -> Self {
        let signed = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        Self {
            window: window.map(signed),
            reply_limit: reply_limit.map(signed),
            ceiling: ceiling.map(signed),
        }
    }

    /// True when a window is known but too small for a trigger.
    pub fn small_window(&self) -> bool {
        self.window.is_some_and(|w| w < MIN_TRIGGER_WINDOW)
    }

    pub fn note(&self) -> Option<WindowNote> {
        self.small_window().then_some(WindowNote::SmallWindow)
    }

    /// `R = min(L, W/4)`, or `W/4` when `L` is unknown. With no window but a
    /// ceiling, the ceiling stands in for `W` (`R = min(L, K/4)`).
    pub fn reserve(&self, ceiling_active: bool) -> Option<i64> {
        let base = match (self.window, self.ceiling) {
            (Some(w), _) => w,
            (None, Some(k)) if ceiling_active => k,
            _ => return None,
        };
        let quarter = base / 4;
        Some(self.reply_limit.map_or(quarter, |l| l.min(quarter)))
    }

    /// `M = max(10% of W, 5,120 - R)`.
    pub fn margin(&self, reserve: i64) -> i64 {
        let tenth = self.window.map_or(0, |w| w / 10);
        tenth.max(MARGIN_FLOOR - reserve)
    }

    /// Compaction trigger `T = W - R - M`, `min`-ed with the ceiling when
    /// `ceiling_active`; with only a ceiling, `T = K`. `None` when there is no
    /// trigger (no window and no ceiling, or a window below 16,384 without an
    /// active ceiling).
    pub fn trigger(&self, ceiling_active: bool) -> Option<i64> {
        let ceiling = if ceiling_active { self.ceiling } else { None };
        let window_trigger = match self.window {
            Some(w) if w >= MIN_TRIGGER_WINDOW => {
                let r = self.reserve(ceiling_active)?;
                let m = self.margin(r);
                Some(w - r - m)
            }
            _ => None,
        };
        match (window_trigger, ceiling) {
            (Some(t), Some(k)) => Some(t.min(k)),
            (Some(t), None) => Some(t),
            (None, Some(k)) if self.window.is_none() => Some(k),
            // A window below 16,384 gets no trigger at all.
            (None, Some(_)) => None,
            (None, None) => None,
        }
    }

    /// `R` and `M` that the trigger and the summary formulas use.
    pub fn reserve_and_margin(&self, ceiling_active: bool) -> Option<(i64, i64)> {
        let r = self.reserve(ceiling_active)?;
        Some((r, self.margin(r)))
    }

    /// Budget of a deterministic compaction (no model call): `W - R - M` when
    /// `W >= 16,384`; `W - min(L, W/4) - 1,024` for a smaller window; half the
    /// failed request's `C` when `W` is unknown.
    pub fn deterministic_budget(&self, failed_request_count: i64) -> i64 {
        match self.window {
            Some(w) if w >= MIN_TRIGGER_WINDOW => {
                let r = self.reserve(false).unwrap_or(0);
                w - r - self.margin(r)
            }
            Some(w) => {
                let r = self.reply_limit.map_or(w / 4, |l| l.min(w / 4));
                w - r - 1_024
            }
            None => failed_request_count / 2,
        }
    }
}

/// Which request of the run a reply limit is computed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// First request of a run: its `C` has no reported count.
    First,
    /// A later request: `C` is the last reported count plus additions, or the
    /// whole-request byte count when the provider reports no usage.
    Later,
    /// The first request after a compaction (not re-compacted).
    AfterCompaction,
}

/// Provider facts the limit depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderFacts {
    /// Anthropic requires the field: `8,192` stands in for an unknown `L`.
    pub requires_reply_limit: bool,
}

/// Outcome of A.4 for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyLimitDecision {
    /// Send the request with this limit (`None`: send no limit field).
    Send(Option<i64>),
    /// The room is below `min(L, 1,024)`: do not send, compact first.
    CompactFirst,
    /// After a compaction the room is still too small: drop recent turns and
    /// ask again; with none kept, the run ends `context_overflow`.
    DropRecentTurns,
}

/// A.4: the reply limit sent with one request.
///
/// `count` is the request's `C` (see [`crate::counting`]).
pub fn reply_limit_for_request(
    params: &WindowParams,
    provider: ProviderFacts,
    kind: RequestKind,
    count: i64,
) -> ReplyLimitDecision {
    let l = match (params.reply_limit, provider.requires_reply_limit) {
        (Some(l), _) => Some(l),
        (None, true) => Some(ANTHROPIC_DEFAULT_REPLY_LIMIT),
        (None, false) => None,
    };
    let Some(w) = params.window else {
        return ReplyLimitDecision::Send(l);
    };
    let quarter = w / 4;
    // Small windows and the first request of a run: min(L, W/4).
    if params.small_window() || kind == RequestKind::First {
        return ReplyLimitDecision::Send(l.map(|l| l.min(quarter)));
    }
    let Some(l) = l else {
        // L unknown (not Anthropic): nothing is sent.
        return ReplyLimitDecision::Send(None);
    };
    let room = w - count - REPLY_SLACK;
    if room < l.min(1_024) {
        return match kind {
            RequestKind::AfterCompaction => ReplyLimitDecision::DropRecentTurns,
            _ => ReplyLimitDecision::CompactFirst,
        };
    }
    ReplyLimitDecision::Send(Some(l.min(room)))
}

/// Sizes of one summary call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummarySizes {
    /// `S = min(4,096, max(512, (T - P)/8))`: tokens of summary text.
    pub text: i64,
    /// Thinking budget `b` (0 when thinking is off), at most 4,096.
    pub thinking: i64,
    /// `Rs = S + b`, the limit sent, bounded by `W - C` of that call.
    pub limit: i64,
}

pub fn summary_text_budget(trigger: i64, mandatory: i64) -> i64 {
    SUMMARY_TEXT_CAP.min(512.max((trigger - mandatory) / 8))
}

/// `thinking_budget` is the budget the provider table asks for (already at
/// most 4,096); `room` is `W - C` of the summary call (`None`: window unknown).
pub fn summary_sizes(
    trigger: i64,
    mandatory: i64,
    thinking_budget: i64,
    room: Option<i64>,
) -> SummarySizes {
    let text = summary_text_budget(trigger, mandatory);
    let thinking = thinking_budget.clamp(0, SUMMARY_THINKING_CAP);
    let mut limit = text + thinking;
    if let Some(room) = room {
        limit = limit.min(room.max(1));
    }
    SummarySizes {
        text,
        thinking,
        limit,
    }
}

/// Tokens of recent turns kept after a summary: `min(20,000, (T - P - B)/2)`;
/// zero when `T - P - B` is not positive.
pub fn kept_recent_budget(trigger: i64, mandatory: i64, summary_tokens: i64) -> i64 {
    let rest = trigger - mandatory - summary_tokens;
    if rest <= 0 {
        0
    } else {
        KEPT_TURNS_CAP.min(rest / 2)
    }
}

/// The room a compaction request must keep free:
/// `max(R, Rs + 1,024, 5,120)`.
pub fn compaction_request_reserve(reserve: i64, summary_limit: i64) -> i64 {
    reserve.max(summary_limit + 1_024).max(MARGIN_FLOOR)
}

/// Fixed-ceiling bookkeeping: a ceiling the run cannot meet is dropped for the
/// rest of the run (`warning {ceiling_unattainable}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CeilingState {
    pub dropped: bool,
}

impl CeilingState {
    /// At the start of a run: `P >= K - 5,120`.
    pub fn check_start(&mut self, ceiling: Option<i64>, mandatory: i64) -> bool {
        if let Some(k) = ceiling {
            if !self.dropped && mandatory >= k - MARGIN_FLOOR {
                self.dropped = true;
                return true;
            }
        }
        false
    }

    /// After a compaction: its first request is still at or above `K`.
    pub fn check_after_compaction(&mut self, ceiling: Option<i64>, first_request: i64) -> bool {
        if let Some(k) = ceiling {
            if !self.dropped && first_request >= k {
                self.dropped = true;
                return true;
            }
        }
        false
    }

    pub fn active(&self) -> bool {
        !self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(w: Option<i64>, l: Option<i64>, k: Option<i64>) -> WindowParams {
        WindowParams {
            window: w,
            reply_limit: l,
            ceiling: k,
        }
    }

    #[test]
    fn trigger_32k_l1024_is_27648() {
        let params = p(Some(32_768), Some(1_024), None);
        let (r, m) = params.reserve_and_margin(true).unwrap();
        assert_eq!((r, m), (1_024, 4_096));
        assert_eq!(params.trigger(true), Some(27_648));
    }

    #[test]
    fn trigger_32k_l8192_is_21300() {
        let params = p(Some(32_768), Some(8_192), None);
        let (r, m) = params.reserve_and_margin(true).unwrap();
        assert_eq!((r, m), (8_192, 3_276));
        assert_eq!(params.trigger(true), Some(21_300));
        // S for a 7,500-token mandatory part is 1,725 tokens.
        assert_eq!(summary_text_budget(21_300, 7_500), 1_725);
    }

    #[test]
    fn smallest_window_with_trigger() {
        for l in [None, Some(256), Some(1_024), Some(4_096), Some(100_000)] {
            let t = p(Some(16_384), l, None).trigger(true).unwrap();
            assert!(t >= 10_650, "T={t} for L={l:?}");
        }
        assert_eq!(p(Some(16_384), None, None).trigger(true), Some(10_650));
    }

    #[test]
    fn windows_below_the_minimum_have_no_trigger() {
        assert_eq!(p(Some(16_383), Some(1_024), None).trigger(true), None);
        assert_eq!(p(Some(4_096), Some(1_024), None).trigger(true), None);
        assert!(p(Some(16_383), None, None).small_window());
        assert!(!p(Some(16_384), None, None).small_window());
        assert_eq!(
            p(Some(4_096), Some(1_024), None).note(),
            Some(WindowNote::SmallWindow)
        );
    }

    #[test]
    fn ceiling_below_and_above_window_trigger_and_unknown_window() {
        // 1M window: window trigger far above 225k, ceiling wins.
        let big = p(Some(1_048_576), Some(8_192), Some(225_000));
        assert_eq!(big.trigger(true), Some(225_000));
        assert!(big.trigger(false).unwrap() > 225_000);
        // Ceiling above the window trigger: the window trigger wins.
        let small = p(Some(32_768), Some(8_192), Some(200_000));
        assert_eq!(small.trigger(true), Some(21_300));
        // Window unknown: T = K, R = min(L, K/4).
        let unk = p(None, Some(100_000), Some(40_000));
        assert_eq!(unk.reserve(true), Some(10_000));
        assert_eq!(unk.trigger(true), Some(40_000));
        // Neither: no trigger.
        assert_eq!(p(None, Some(8_192), None).trigger(true), None);
    }

    #[test]
    fn ceiling_unattainable_is_dropped_once() {
        let mut s = CeilingState::default();
        assert!(s.check_start(Some(50_000), 60_000));
        assert!(!s.active());
        assert!(!s.check_start(Some(50_000), 60_000)); // one warning only
        let mut s = CeilingState::default();
        assert!(!s.check_start(Some(225_000), 10_000));
        assert!(s.check_after_compaction(Some(225_000), 225_000));
        assert!(!s.check_after_compaction(Some(225_000), 300_000));
    }

    #[test]
    fn reply_limit_formulas() {
        let params = p(Some(32_768), Some(8_192), None);
        let plain = ProviderFacts {
            requires_reply_limit: false,
        };
        // First request: min(L, W/4) = 8,192.
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::First, 7_500),
            ReplyLimitDecision::Send(Some(8_192))
        );
        // Later request: min(L, W - C - 4,096).
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::Later, 21_299),
            ReplyLimitDecision::Send(Some(7_373))
        );
        // Room below min(L, 1,024): compact first.
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::Later, 28_000),
            ReplyLimitDecision::CompactFirst
        );
        // W - C - 4,096 = 1,023 < 1,024.
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::Later, 32_768 - 4_096 - 1_023),
            ReplyLimitDecision::CompactFirst
        );
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::Later, 32_768 - 4_096 - 1_024),
            ReplyLimitDecision::Send(Some(1_024))
        );
        // After a compaction the same shortfall drops recent turns instead.
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::AfterCompaction, 28_000),
            ReplyLimitDecision::DropRecentTurns
        );
    }

    #[test]
    fn caller_limit_of_512_with_room_is_sent_as_512() {
        let params = p(Some(32_768), Some(512), None);
        let plain = ProviderFacts {
            requires_reply_limit: false,
        };
        assert_eq!(
            reply_limit_for_request(&params, plain, RequestKind::AfterCompaction, 10_000),
            ReplyLimitDecision::Send(Some(512))
        );
    }

    #[test]
    fn unknown_window_and_unknown_limit() {
        let plain = ProviderFacts {
            requires_reply_limit: false,
        };
        let anthropic = ProviderFacts {
            requires_reply_limit: true,
        };
        let none = p(None, None, None);
        assert_eq!(
            reply_limit_for_request(&none, plain, RequestKind::Later, 99),
            ReplyLimitDecision::Send(None)
        );
        assert_eq!(
            reply_limit_for_request(&none, anthropic, RequestKind::Later, 99),
            ReplyLimitDecision::Send(Some(8_192))
        );
        assert_eq!(
            reply_limit_for_request(&p(None, Some(2_000), None), plain, RequestKind::First, 0),
            ReplyLimitDecision::Send(Some(2_000))
        );
        // Window known, L unknown: nothing, except Anthropic (8,192 in the formula).
        let w = p(Some(32_768), None, None);
        assert_eq!(
            reply_limit_for_request(&w, plain, RequestKind::Later, 10_000),
            ReplyLimitDecision::Send(None)
        );
        assert_eq!(
            reply_limit_for_request(&w, anthropic, RequestKind::Later, 10_000),
            ReplyLimitDecision::Send(Some(8_192))
        );
        assert_eq!(
            reply_limit_for_request(&w, plain, RequestKind::First, 0),
            ReplyLimitDecision::Send(None)
        );
        assert_eq!(
            reply_limit_for_request(&w, anthropic, RequestKind::First, 0),
            ReplyLimitDecision::Send(Some(8_192))
        );
    }

    #[test]
    fn small_windows_use_quarter_on_every_request() {
        let plain = ProviderFacts {
            requires_reply_limit: false,
        };
        let params = p(Some(4_096), Some(1_024), None);
        for kind in [
            RequestKind::First,
            RequestKind::Later,
            RequestKind::AfterCompaction,
        ] {
            assert_eq!(
                reply_limit_for_request(&params, plain, kind, 3_500),
                ReplyLimitDecision::Send(Some(1_024))
            );
        }
        let big_l = p(Some(16_383), Some(100_000), None);
        assert_eq!(
            reply_limit_for_request(&big_l, plain, RequestKind::Later, 9_999),
            ReplyLimitDecision::Send(Some(16_383 / 4))
        );
    }

    #[test]
    fn deterministic_budget_cases() {
        // W = 4,096, L = 1,024: 4,096 - 1,024 - 1,024 = 2,048.
        assert_eq!(
            p(Some(4_096), Some(1_024), None).deterministic_budget(0),
            2_048
        );
        // W >= 16,384: W - R - M.
        assert_eq!(
            p(Some(32_768), Some(1_024), None).deterministic_budget(0),
            27_648
        );
        // Unknown W: half the failed request's C.
        assert_eq!(p(None, None, None).deterministic_budget(90_001), 45_000);
    }

    #[test]
    fn summary_sizes_at_s512_and_s4096() {
        // S = 512 when (T - P)/8 is small; Rs = S + thinking budget.
        let s = summary_sizes(10_650, 7_500, 0, Some(20_000));
        assert_eq!((s.text, s.limit), (512, 512));
        let s = summary_sizes(10_650, 7_500, 4_096, Some(20_000));
        assert_eq!((s.text, s.thinking, s.limit), (512, 4_096, 4_608));
        // S = 4,096 on a big window.
        let s = summary_sizes(900_000, 10_000, 4_096, None);
        assert_eq!((s.text, s.limit), (4_096, 8_192));
        // Bounded by the room W - C of the call.
        let s = summary_sizes(900_000, 10_000, 4_096, Some(3_000));
        assert_eq!(s.limit, 3_000);
        // Budgets above 4,096 are capped.
        assert_eq!(summary_sizes(900_000, 0, 20_000, None).thinking, 4_096);
    }

    #[test]
    fn kept_recent_budget_rules() {
        assert_eq!(kept_recent_budget(900_000, 10_000, 4_000), 20_000);
        assert_eq!(
            kept_recent_budget(21_300, 7_500, 1_800),
            (21_300 - 7_500 - 1_800) / 2
        );
        assert_eq!(kept_recent_budget(10_000, 9_000, 2_000), 0);
    }

    #[test]
    fn compaction_request_reserve_takes_the_maximum() {
        assert_eq!(compaction_request_reserve(1_024, 512), 5_120);
        assert_eq!(compaction_request_reserve(8_192, 512), 8_192);
        assert_eq!(compaction_request_reserve(1_024, 8_192), 9_216);
    }
}

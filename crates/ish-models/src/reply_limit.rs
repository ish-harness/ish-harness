//! The reply limit a request carries and the summary call's limit.

/// The reply limit Anthropic is sent when neither the caller nor the model-limits table has one.
pub const ANTHROPIC_DEFAULT_REPLY_LIMIT: u32 = 8_192;
/// The smallest context window a caller may give: a request asks for a quarter of the window at most, so
/// a smaller one leaves no room for a reply.
pub const MIN_CONTEXT_WINDOW: u64 = 4;
/// Tokens always kept between the prompt and the window.
pub const WINDOW_MARGIN: i64 = 4_096;
/// The room below which the request is not sent (compaction runs first) is min(L, this).
pub const MIN_ROOM: u32 = 1_024;
/// The smallest context window that uses a compaction trigger and margin check.
pub const MIN_TRIGGER_WINDOW: u64 = 16_384;

/// The prompt count C of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptCount {
    pub tokens: u64,
    /// True when C rests on a count the provider reported (plus additions since), false when it
    /// is an estimate counted from the request's bytes.
    pub reported: bool,
}

/// What the reply limit depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitInputs {
    /// L: the caller's limit, else the model-limits table's, else unknown.
    pub reply_limit: Option<u32>,
    /// W: the caller's window, else the table's, else unknown.
    pub window: Option<u64>,
    pub prompt: Option<PromptCount>,
    /// The first request of a run: its C has no reported count.
    pub first_request: bool,
    /// The provider requires the field (Anthropic).
    pub requires_limit: bool,
}

/// The outcome of the reply-limit rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyLimit {
    /// Send this value in the provider's field (`None`: send no field).
    Send(Option<u32>),
    /// W − C − 4,096 is below min(L, 1,024): the request is not sent; compaction runs first.
    RoomTooSmall { room: i64, needed: u32 },
}

impl ReplyLimit {
    pub fn limit(self) -> Option<u32> {
        match self {
            Self::Send(limit) => limit,
            Self::RoomTooSmall { .. } => None,
        }
    }
}

/// The limit sent: L when W is unknown; min(L, W/4) on the first request of a run; otherwise
/// min(L, W − C − 4,096), and not sent when that room is below min(L, 1,024); nothing when L is
/// unknown, except on Anthropic, which requires the field (8,192 when unknown, used as L).
pub fn plan_reply_limit(inputs: LimitInputs) -> ReplyLimit {
    let limit = inputs.reply_limit.or(if inputs.requires_limit {
        Some(ANTHROPIC_DEFAULT_REPLY_LIMIT)
    } else {
        None
    });
    let Some(limit) = limit else {
        return ReplyLimit::Send(None);
    };
    let Some(window) = inputs.window else {
        return ReplyLimit::Send(Some(limit));
    };
    let quarter = (window / 4).min(u32::MAX as u64) as u32;
    if window < MIN_TRIGGER_WINDOW || inputs.first_request {
        return ReplyLimit::Send(Some(limit.min(quarter)));
    }
    let Some(prompt) = inputs.prompt else {
        return ReplyLimit::Send(Some(limit.min(quarter)));
    };
    let window = window.min(i64::MAX as u64) as i64;
    let room = window - prompt.tokens as i64 - WINDOW_MARGIN;
    let needed = limit.min(MIN_ROOM);
    if room < needed as i64 {
        return ReplyLimit::RoomTooSmall { room, needed };
    }
    ReplyLimit::Send(Some(limit.min(room.min(u32::MAX as i64) as u32)))
}

/// A summary call's limit Rs = S + b, bounded by W − C of that call when both are known, and by
/// W when only the window is known: a limit that cannot fit is never sent.
pub fn summary_reply_limit(
    text_tokens: u32,
    thinking_budget: u32,
    window: Option<u64>,
    prompt: Option<PromptCount>,
) -> ReplyLimit {
    let wanted = text_tokens.saturating_add(thinking_budget);
    let Some(window) = window else {
        return ReplyLimit::Send(Some(wanted));
    };
    let window = window.min(i64::MAX as u64) as i64;
    let room = window - prompt.map_or(0, |prompt| prompt.tokens as i64);
    if room < text_tokens as i64 {
        ReplyLimit::RoomTooSmall {
            room,
            needed: text_tokens,
        }
    } else {
        ReplyLimit::Send(Some(wanted.min(room.min(u32::MAX as i64) as u32)))
    }
}

/// The limit of the retry after a 400 for a length error: the limit halved (at least 1).
pub fn halved(limit: u32) -> u32 {
    (limit / 2).max(1)
}

/// The limit of the strict-window retry after a context error below the trigger: the limit sent
/// halved, or W/4 when none was sent, or 4,096 when W is unknown too.
pub fn strict_window_retry_limit(sent: Option<u32>, window: Option<u64>) -> u32 {
    match (sent, window) {
        (Some(limit), _) => halved(limit),
        (None, Some(window)) => ((window / 4).min(u32::MAX as u64) as u32).max(1),
        (None, None) => 4_096,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(l: Option<u32>, w: Option<u64>, c: Option<(u64, bool)>, first: bool) -> LimitInputs {
        LimitInputs {
            reply_limit: l,
            window: w,
            prompt: c.map(|(tokens, reported)| PromptCount { tokens, reported }),
            first_request: first,
            requires_limit: false,
        }
    }

    #[test]
    fn an_absurdly_large_window_leaves_the_limit_whole() {
        for window in [1 << 63, u64::MAX] {
            let planned =
                plan_reply_limit(inputs(Some(8_000), Some(window), Some((1, true)), false));
            assert_eq!(planned, ReplyLimit::Send(Some(8_000)), "{window}");
            let summary = summary_reply_limit(2_000, 1_000, Some(window), None);
            assert_eq!(summary, ReplyLimit::Send(Some(3_000)), "{window}");
        }
    }

    #[test]
    fn the_limit_is_l_when_the_window_is_unknown_and_nothing_when_l_is_unknown() {
        assert_eq!(
            plan_reply_limit(inputs(Some(8_000), None, None, true)),
            ReplyLimit::Send(Some(8_000))
        );
        assert_eq!(
            plan_reply_limit(inputs(None, Some(128_000), Some((1, true)), false)),
            ReplyLimit::Send(None)
        );
        assert_eq!(
            plan_reply_limit(inputs(None, None, None, true)),
            ReplyLimit::Send(None)
        );
    }

    #[test]
    fn anthropic_always_sends_a_limit_with_8192_when_unknown() {
        let mut anthropic = inputs(None, None, None, true);
        anthropic.requires_limit = true;
        assert_eq!(plan_reply_limit(anthropic), ReplyLimit::Send(Some(8_192)));
        anthropic.window = Some(16_384);
        assert_eq!(plan_reply_limit(anthropic), ReplyLimit::Send(Some(4_096)));
    }

    #[test]
    fn the_first_request_of_a_run_is_min_l_and_a_quarter_window() {
        assert_eq!(
            plan_reply_limit(inputs(Some(64_000), Some(128_000), None, true)),
            ReplyLimit::Send(Some(32_000))
        );
        assert_eq!(
            plan_reply_limit(inputs(Some(512), Some(128_000), None, true)),
            ReplyLimit::Send(Some(512))
        );
    }

    #[test]
    fn later_requests_are_min_l_and_the_room_left() {
        // W = 128000, C = 100000: room 23904
        assert_eq!(
            plan_reply_limit(inputs(
                Some(64_000),
                Some(128_000),
                Some((100_000, true)),
                false
            )),
            ReplyLimit::Send(Some(23_904))
        );
        // a caller's 512 with ample room is sent as 512
        assert_eq!(
            plan_reply_limit(inputs(Some(512), Some(128_000), Some((1_000, true)), false)),
            ReplyLimit::Send(Some(512))
        );
    }

    #[test]
    fn a_request_without_room_is_not_sent() {
        // W = 32768, C = 28000 -> room 672 < min(8192, 1024)
        match plan_reply_limit(inputs(
            Some(8_192),
            Some(32_768),
            Some((28_000, true)),
            false,
        )) {
            ReplyLimit::RoomTooSmall { room, needed } => {
                assert_eq!(room, 672);
                assert_eq!(needed, 1_024);
            }
            other => panic!("{other:?}"),
        }
        // the room is judged against min(L, 1024): L = 512 fits in 672
        assert_eq!(
            plan_reply_limit(inputs(Some(512), Some(32_768), Some((28_000, true)), false)),
            ReplyLimit::Send(Some(512))
        );
    }

    #[test]
    fn the_limit_never_exceeds_the_room_even_for_an_estimated_prompt() {
        assert_eq!(
            plan_reply_limit(inputs(
                Some(8_192),
                Some(16_384),
                Some((9_000, false)),
                false
            )),
            ReplyLimit::Send(Some(3_288))
        );
    }

    #[test]
    fn summary_limits_are_s_plus_budget_bounded_by_the_room() {
        let c = Some(PromptCount {
            tokens: 10_000,
            reported: true,
        });
        assert_eq!(
            summary_reply_limit(512, 4_096, Some(32_768), c),
            ReplyLimit::Send(Some(4_608))
        );
        assert_eq!(
            summary_reply_limit(4_096, 4_096, Some(32_768), c),
            ReplyLimit::Send(Some(8_192))
        );
        assert_eq!(
            summary_reply_limit(4_096, 4_096, Some(12_000), c),
            ReplyLimit::RoomTooSmall {
                room: 2_000,
                needed: 4_096
            }
        );
        assert_eq!(
            summary_reply_limit(512, 0, None, None),
            ReplyLimit::Send(Some(512))
        );
        // the window alone still bounds the limit
        assert_eq!(
            summary_reply_limit(4_096, 4_096, Some(6_000), None),
            ReplyLimit::Send(Some(6_000))
        );
        assert_eq!(
            summary_reply_limit(4_096, 4_096, Some(2_000), None),
            ReplyLimit::RoomTooSmall {
                room: 2_000,
                needed: 4_096
            }
        );
    }

    #[test]
    fn retry_limits_follow_the_plan() {
        assert_eq!(halved(8_192), 4_096);
        assert_eq!(halved(1), 1);
        assert_eq!(strict_window_retry_limit(Some(8_192), Some(32_768)), 4_096);
        assert_eq!(strict_window_retry_limit(None, Some(32_768)), 8_192);
        assert_eq!(strict_window_retry_limit(None, None), 4_096);
    }

    #[test]
    fn small_windows_below_16384_send_min_l_and_quarter_on_every_request() {
        assert_eq!(
            plan_reply_limit(inputs(Some(1_024), Some(4_096), Some((1_000, true)), false)),
            ReplyLimit::Send(Some(1_024))
        );
        assert_eq!(
            plan_reply_limit(inputs(
                Some(8_192),
                Some(16_383),
                Some((15_000, true)),
                false
            )),
            ReplyLimit::Send(Some(4_095))
        );
        assert!(matches!(
            plan_reply_limit(inputs(
                Some(8_192),
                Some(16_384),
                Some((12_000, true)),
                false
            )),
            ReplyLimit::RoomTooSmall {
                room: 288,
                needed: 1_024
            }
        ));
    }
}

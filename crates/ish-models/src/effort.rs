//! Reasoning effort: the one mapping table, validation, thinking budgets and the reply-limit room
//! rules (plan A.1).

/// Thinking budgets of the effort levels on providers whose reasoning has a token budget
/// (Anthropic `budget_tokens`, Gemini 2.x `thinkingBudget`).
pub const LOW_BUDGET: u32 = 4_096;
pub const MEDIUM_BUDGET: u32 = 16_384;
pub const HIGH_BUDGET: u32 = 32_768;
/// Anthropic's smallest `budget_tokens`.
pub const ANTHROPIC_MIN_BUDGET: u32 = 1_024;
/// Thinking is skipped when the room for the reply is below this.
pub const MIN_ROOM_FOR_THINKING: u64 = 2_048;
/// Always left for the visible reply when the budget is clamped to the room.
pub const REPLY_MARGIN: u64 = 1_024;
/// A summary call's thinking budget never exceeds this.
pub const SUMMARY_BUDGET_CAP: u32 = 4_096;

/// Strings Gemini and Anthropic accept as an effort.
pub const ACCEPTED: [&str; 9] = [
    "none", "off", "default", "minimal", "low", "medium", "high", "xhigh", "max",
];

/// What the effort string asks for on a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortClass {
    /// `default`: no effort field on any provider.
    Default,
    /// `none` / `off`.
    Off,
    Low,
    Medium,
    High,
}

/// Validate an effort string for a provider. Chat Completions and Responses accept every string;
/// Gemini and Anthropic accept [`ACCEPTED`] only.
pub fn validate(provider: &str, effort: &str) -> Result<(), String> {
    if matches!(provider, "anthropic" | "gemini") && !ACCEPTED.contains(&effort) {
        return Err(format!(
            "ModelConfigurationError: reasoning_effort '{effort}' is not accepted for provider '{provider}'; accepted values: {}",
            ACCEPTED.join(", ")
        ));
    }
    Ok(())
}

/// Classify an effort for Gemini and Anthropic: `minimal` → low, `xhigh` and `max` → high.
pub fn classify(effort: &str) -> Option<EffortClass> {
    Some(match effort {
        "default" => EffortClass::Default,
        "none" | "off" => EffortClass::Off,
        "minimal" | "low" => EffortClass::Low,
        "medium" => EffortClass::Medium,
        "high" | "xhigh" | "max" => EffortClass::High,
        _ => return None,
    })
}

/// The table budget of an effort class.
pub fn table_budget(class: EffortClass) -> Option<u32> {
    match class {
        EffortClass::Low => Some(LOW_BUDGET),
        EffortClass::Medium => Some(MEDIUM_BUDGET),
        EffortClass::High => Some(HIGH_BUDGET),
        EffortClass::Default | EffortClass::Off => None,
    }
}

/// Whether a Gemini model takes `thinkingLevel` (the 3 family and later) rather than a
/// `thinkingBudget` (the 2.x family).
pub fn gemini_has_thinking_levels(model: &str) -> bool {
    let name = model.to_ascii_lowercase();
    let name = name.strip_prefix("models/").unwrap_or(&name);
    let Some(rest) = name.strip_prefix("gemini-") else {
        return false;
    };
    let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    major.parse::<u32>().is_ok_and(|major| major >= 3)
}

/// How a call's thinking is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Thinking {
    /// Send no thinking configuration (effort off, `default`, or none set).
    None,
    /// Send no thinking because the room is too small: a `thinking_skipped` warning says so.
    Skipped { reason: String },
    /// A token budget (`budget_tokens` / `thinkingBudget`).
    Budget(u32),
    /// A Gemini `thinkingLevel` (`low`, `medium` or `high`).
    Level(&'static str),
}

/// The room a call leaves for the reply, as far as A.1 needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// The reply limit sent in the provider's field.
    Limit(u32),
    /// No reply limit is sent and the window is known: the room in tokens (may be negative).
    Computed(i64),
    /// No reply limit and no window: the table's budget applies unclamped.
    Unbounded,
}

/// The room when no reply limit is sent (Gemini with the limit unknown) and the window W is known:
/// min(W/4, W − C − 4,096) on the first request and W − C − 4,096 later.
pub fn room_without_limit(window: u64, prompt: u64, first_request: bool) -> i64 {
    let after_prompt = window as i64 - prompt as i64 - 4_096;
    if first_request {
        (window as i64 / 4).min(after_prompt)
    } else {
        after_prompt
    }
}

/// Decide a turn call's thinking for Anthropic and Gemini.
///
/// The budget is clamped to the room minus 1,024; thinking is skipped when the room is below 2,048.
pub fn plan_turn_thinking(provider: &str, model: &str, effort: &str, room: Room) -> Thinking {
    let Some(class) = classify(effort) else {
        return Thinking::None;
    };
    let Some(table) = table_budget(class) else {
        return Thinking::None;
    };
    let room_tokens: Option<i64> = match room {
        Room::Limit(limit) => Some(limit as i64),
        Room::Computed(room) => Some(room),
        Room::Unbounded => None,
    };
    if let Some(room) = room_tokens {
        if room < MIN_ROOM_FOR_THINKING as i64 {
            return Thinking::Skipped {
                reason: format!(
                    "the room for the reply, {room} tokens, is below {MIN_ROOM_FOR_THINKING}"
                ),
            };
        }
    }
    if provider == "gemini" && gemini_has_thinking_levels(model) {
        return Thinking::Level(level_name(class));
    }
    let budget = match room_tokens {
        Some(room) => table.min((room - REPLY_MARGIN as i64).max(0) as u32),
        None => table,
    };
    if provider == "anthropic" && budget < ANTHROPIC_MIN_BUDGET {
        return Thinking::Skipped {
            reason: format!(
                "the budget {budget} is below the provider's minimum {ANTHROPIC_MIN_BUDGET}"
            ),
        };
    }
    Thinking::Budget(budget)
}

fn level_name(class: EffortClass) -> &'static str {
    match class {
        EffortClass::Low => "low",
        EffortClass::Medium => "medium",
        _ => "high",
    }
}

/// A summary call's thinking: the budget is capped at 4,096, the clamp is skipped, and models with
/// levels use `low`. On Anthropic a budget below 1,024 turns thinking off for the call.
pub fn plan_summary_thinking(provider: &str, model: &str, effort: &str) -> Thinking {
    let Some(class) = classify(effort) else {
        return Thinking::None;
    };
    let Some(table) = table_budget(class) else {
        return Thinking::None;
    };
    if provider == "gemini" && gemini_has_thinking_levels(model) {
        return Thinking::Level("low");
    }
    let budget = table.min(SUMMARY_BUDGET_CAP);
    if provider == "anthropic" && budget < ANTHROPIC_MIN_BUDGET {
        return Thinking::None;
    }
    Thinking::Budget(budget)
}

/// The thinking budget a summary call adds to its reply limit (Rs = S + b): the numeric budget on
/// Anthropic and Gemini with a budget, and 4,096 on Chat Completions and Responses when an effort
/// other than `none` is sent (their reasoning shares the reply limit); zero otherwise (including a
/// Gemini level model, where a level has no exact token budget).
pub fn summary_budget_in_limit(provider: &str, model: &str, effort: Option<&str>) -> u32 {
    let Some(effort) = effort else {
        return 0;
    };
    match provider {
        "anthropic" | "gemini" => match plan_summary_thinking(provider, model, effort) {
            Thinking::Budget(budget) => budget,
            // `thinkingLevel` has no exact token budget: the limit only targets S.
            _ => 0,
        },
        _ => {
            if matches!(effort, "none" | "default") {
                0
            } else {
                SUMMARY_BUDGET_CAP
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_strings_are_validated_for_gemini_and_anthropic_only() {
        for provider in ["gemini", "anthropic"] {
            for effort in ACCEPTED {
                assert!(validate(provider, effort).is_ok(), "{provider} {effort}");
            }
            let error = validate(provider, "extreme").unwrap_err();
            assert!(error.contains("extreme"), "{error}");
            assert!(error.contains("xhigh"), "{error}");
        }
        for provider in ["openai_chat", "openai_responses"] {
            assert!(validate(provider, "extreme").is_ok());
        }
    }

    #[test]
    fn effort_classes_follow_the_plan_table() {
        assert_eq!(classify("minimal"), Some(EffortClass::Low));
        assert_eq!(classify("xhigh"), Some(EffortClass::High));
        assert_eq!(classify("max"), Some(EffortClass::High));
        assert_eq!(classify("default"), Some(EffortClass::Default));
        assert_eq!(classify("none"), Some(EffortClass::Off));
        assert_eq!(classify("off"), Some(EffortClass::Off));
        assert_eq!(classify("extreme"), None);
    }

    #[test]
    fn thinking_levels_belong_to_gemini_3_and_later() {
        assert!(gemini_has_thinking_levels("gemini-3-flash-preview"));
        assert!(gemini_has_thinking_levels("models/gemini-3.5-flash"));
        assert!(gemini_has_thinking_levels("gemini-10-pro"));
        assert!(!gemini_has_thinking_levels("gemini-2.5-flash"));
        assert!(!gemini_has_thinking_levels("gpt-4o"));
    }

    #[test]
    fn a_4096_reply_limit_at_high_gives_a_3072_budget() {
        assert_eq!(
            plan_turn_thinking("gemini", "gemini-2.5-flash", "high", Room::Limit(4_096)),
            Thinking::Budget(3_072)
        );
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-x", "high", Room::Limit(4_096)),
            Thinking::Budget(3_072)
        );
    }

    #[test]
    fn a_reply_limit_below_2048_skips_thinking() {
        for limit in [1_024, 2_047] {
            assert!(matches!(
                plan_turn_thinking("anthropic", "claude-x", "high", Room::Limit(limit)),
                Thinking::Skipped { .. }
            ));
        }
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-x", "low", Room::Limit(2_048)),
            Thinking::Budget(1_024)
        );
    }

    #[test]
    fn effort_off_and_default_send_no_thinking() {
        for effort in ["none", "off", "default"] {
            assert_eq!(
                plan_turn_thinking("anthropic", "claude-x", effort, Room::Limit(64_000)),
                Thinking::None
            );
        }
    }

    #[test]
    fn the_table_budget_applies_when_the_room_is_ample_or_unbounded() {
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-x", "minimal", Room::Unbounded),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-x", "medium", Room::Limit(64_000)),
            Thinking::Budget(16_384)
        );
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-x", "max", Room::Limit(64_000)),
            Thinking::Budget(32_768)
        );
    }

    #[test]
    fn without_a_reply_limit_the_room_comes_from_the_window() {
        // first request: min(W/4, W - C - 4096)
        assert_eq!(room_without_limit(100_000, 10_000, true), 25_000);
        assert_eq!(room_without_limit(100_000, 90_000, true), 5_904);
        // later: W - C - 4096
        assert_eq!(room_without_limit(100_000, 10_000, false), 85_904);
        assert!(matches!(
            plan_turn_thinking("gemini", "gemini-2.5-flash", "high", Room::Computed(2_047)),
            Thinking::Skipped { .. }
        ));
        assert_eq!(
            plan_turn_thinking("gemini", "gemini-2.5-flash", "high", Room::Computed(5_904)),
            Thinking::Budget(4_880)
        );
    }

    #[test]
    fn gemini_level_models_send_a_level_and_summary_calls_send_low() {
        assert_eq!(
            plan_turn_thinking("gemini", "gemini-3-flash", "xhigh", Room::Limit(8_192)),
            Thinking::Level("high")
        );
        assert_eq!(
            plan_summary_thinking("gemini", "gemini-3-flash", "high"),
            Thinking::Level("low")
        );
    }

    #[test]
    fn summary_budgets_are_capped_at_4096_and_unclamped() {
        assert_eq!(
            plan_summary_thinking("anthropic", "claude-x", "high"),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            plan_summary_thinking("gemini", "gemini-2.5-flash", "medium"),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            summary_budget_in_limit("anthropic", "claude-x", Some("high")),
            4_096
        );
        assert_eq!(
            summary_budget_in_limit("openai_chat", "gpt-4o", Some("low")),
            4_096
        );
        assert_eq!(
            summary_budget_in_limit("openai_chat", "gpt-4o", Some("none")),
            0
        );
        assert_eq!(summary_budget_in_limit("openai_chat", "gpt-4o", None), 0);
        assert_eq!(
            summary_budget_in_limit("gemini", "gemini-3-flash", Some("high")),
            0
        );
    }
}

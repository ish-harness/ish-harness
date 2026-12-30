//! Reasoning effort: the one mapping table, validation, thinking budgets and the reply-limit room
//! rules.

use crate::limits::{anthropic_surface, AnthropicThinking, AnthropicThinkingOff};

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
///
/// A Gemini name with no version number (`gemini-helium`, a `-latest` alias) is a current model
/// and takes levels: only the 1.x and 2.x families are older.
pub fn gemini_has_thinking_levels(model: &str) -> bool {
    let name = crate::limits::normalize(model);
    let Some(rest) = name.strip_prefix("gemini-") else {
        return false;
    };
    let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    major
        .parse::<u32>()
        .map_or(major.is_empty(), |major| major >= 3)
}

/// The level of an effort class. Gemini 3 Pro takes `low` and `high` only (not 3.1 Pro), so
/// `medium` is sent as `high`, its default.
fn gemini_level(model: &str, class: EffortClass) -> &'static str {
    match level_name(class) {
        "medium" if crate::limits::normalize(model).starts_with("gemini-3-pro") => "high",
        level => level,
    }
}

/// The Gemini level models that take `thinkingLevel: "minimal"` (Google's thinking quickstart:
/// Gemini Helium and the 3.6 / 3.5 / 3.1 Flash-Lite / 3 Flash models). Every level model takes
/// `low`.
fn gemini_takes_minimal(model: &str) -> bool {
    let name = crate::limits::normalize(model);
    [
        "gemini-helium",
        "gemini-3.6-flash",
        "gemini-3.5-flash",
        "gemini-3.1-flash-lite",
        "gemini-3-flash",
    ]
    .iter()
    .any(|family| name.starts_with(family))
}

/// The largest `thinkingBudget` of the Gemini 2.5 Flash family (2.5 Pro takes 32,768).
const GEMINI_FLASH_MAX_BUDGET: u32 = 24_576;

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
    /// Anthropic adaptive thinking with this `output_config.effort` level (`low`, `medium`,
    /// `high`, `xhigh` or `max`).
    Adaptive(&'static str),
    /// Effort `none`/`off` on a model that thinks unless told not to and can be told: Gemini 2.5
    /// Flash and Flash-Lite (sent as `thinkingBudget: 0`) and the Anthropic models that take
    /// `thinking: {"type": "disabled"}`.
    Disabled,
    /// Effort `none`/`off` on Claude Sonnet 5.5: `thinking: {"type": "between_tools"}`.
    BetweenTools,
    /// Effort `none`/`off` on a Gemini level model, which cannot turn thinking off: its lowest
    /// `thinkingLevel` (`minimal` or `low`), with no thought summaries asked for.
    LowestLevel(&'static str),
}

/// How effort `none`/`off` is sent.
///
/// Gemini 2.5 Flash and Flash-Lite think by default and take `thinkingBudget: 0`; 2.5 Pro cannot
/// turn thinking off (it refuses a budget of 0) and 2.0 models do not think, so they get nothing.
/// A level model (the 3 family and later) always thinks and takes no budget: it gets the lowest
/// level it has, `minimal` or else `low`, where no field would leave its default level on.
///
/// Anthropic, by the model's table row: a model that thinks only when asked gets no field; one
/// that thinks unless told not to gets `disabled` (Claude Sonnet 5.5: `between_tools`); one that
/// always thinks and refuses `disabled` gets adaptive thinking at effort `low`, the least it can
/// be asked for. An unknown name gets no field, which every model accepts.
fn thinking_off(provider: &str, model: &str) -> Thinking {
    match provider {
        "gemini" => {
            let name = crate::limits::normalize(model);
            if gemini_has_thinking_levels(model) {
                Thinking::LowestLevel(if gemini_takes_minimal(model) {
                    "minimal"
                } else {
                    "low"
                })
            } else if name.starts_with("gemini-2.5-flash") {
                Thinking::Disabled
            } else {
                Thinking::None
            }
        }
        "anthropic" => match anthropic_surface(model).thinking_off {
            AnthropicThinkingOff::Omit => Thinking::None,
            AnthropicThinkingOff::Disabled => Thinking::Disabled,
            AnthropicThinkingOff::BetweenTools => Thinking::BetweenTools,
            AnthropicThinkingOff::LowEffort => Thinking::Adaptive("low"),
        },
        _ => Thinking::None,
    }
}

/// The Anthropic effort level of an effort string on a model with adaptive thinking: `minimal` →
/// `low`; `xhigh` → `high` on a model without that level; the others as written.
fn anthropic_effort_level(effort: &str, xhigh: bool) -> Option<&'static str> {
    Some(match effort {
        "minimal" | "low" => "low",
        "medium" => "medium",
        "high" => "high",
        "xhigh" if xhigh => "xhigh",
        "xhigh" => "high",
        "max" => "max",
        _ => return None,
    })
}

/// Whether `model` takes adaptive thinking on Anthropic (from the model table; an unknown name
/// does), and whether it takes the `xhigh` level.
fn anthropic_adaptive(provider: &str, model: &str) -> Option<bool> {
    if provider != "anthropic" {
        return None;
    }
    match anthropic_surface(model).thinking {
        AnthropicThinking::Adaptive { xhigh } => Some(xhigh),
        AnthropicThinking::Budget => None,
    }
}

/// The efforts to offer for a model: those that are something of their own there, in the order of [`ACCEPTED`] with
/// `default` first. One that is sent as another one is left out (`minimal` as `low`, `off` as `none`, `xhigh` on a model
/// without that level), and so is `none` on a model that cannot do without thinking. `None`: what the model takes is not
/// known, or its API leaves that to the model.
pub fn offered(provider: &str, model: &str) -> Option<Vec<&'static str>> {
    crate::limits::lookup(model).filter(|known| known.provider == provider)?;
    let sent = |effort: &str| plan_turn_thinking(provider, model, effort, Room::Unbounded);
    let off = match sent("none") {
        // Anthropic's models without the field do not think, Gemini's do
        Thinking::None => provider == "anthropic",
        Thinking::Adaptive(_) => false,
        Thinking::LowestLevel(level) => Thinking::Level(level) != sent("low"),
        _ => true,
    };
    let mut levels: Vec<&'static str> = Vec::new();
    // `medium` after `high`: where both are sent as `high`, that is the one to name
    for level in ["low", "high", "medium", "xhigh", "max"] {
        if !levels.iter().any(|known| sent(known) == sent(level)) {
            levels.push(level);
        }
    }
    let there = |effort: &&str| match *effort {
        "default" => true,
        "none" => off,
        level => levels.contains(&level),
    };
    let order = ["default", "none", "low", "medium", "high", "xhigh", "max"];
    Some(order.into_iter().filter(there).collect())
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
    // a count too large for the arithmetic is the largest one, never a negative or a small one
    let signed = |tokens: u64| i64::try_from(tokens).unwrap_or(i64::MAX);
    let after_prompt = signed(window)
        .saturating_sub(signed(prompt))
        .saturating_sub(4_096);
    if first_request {
        (signed(window) / 4).min(after_prompt)
    } else {
        after_prompt
    }
}

/// Decide a turn call's thinking for Anthropic and Gemini.
///
/// The budget is clamped to the room minus 1,024; thinking is skipped when the room is below 2,048.
/// An Anthropic model with adaptive thinking gets the effort level instead of a budget.
pub fn plan_turn_thinking(provider: &str, model: &str, effort: &str, room: Room) -> Thinking {
    let Some(class) = classify(effort) else {
        return Thinking::None;
    };
    if class == EffortClass::Off {
        return thinking_off(provider, model);
    }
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
        return Thinking::Level(gemini_level(model, class));
    }
    if let Some(xhigh) = anthropic_adaptive(provider, model) {
        return anthropic_effort_level(effort, xhigh).map_or(Thinking::None, Thinking::Adaptive);
    }
    let table = if provider == "gemini" && crate::limits::normalize(model).contains("flash") {
        table.min(GEMINI_FLASH_MAX_BUDGET)
    } else {
        table
    };
    let budget = match room_tokens {
        Some(room) => {
            let left = room.saturating_sub(REPLY_MARGIN as i64).max(0);
            table.min(u32::try_from(left).unwrap_or(u32::MAX))
        }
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
/// levels (Gemini) or adaptive thinking (Anthropic) use `low`.
///
/// On Anthropic, `budget_tokens` must stay below the `max_tokens` sent: with `limit` (the reply
/// limit actually sent, which the room can hold below S + b) the budget leaves the summary text
/// min(S, 1,024) of it (S is `text_tokens`), and a budget below 1,024 turns thinking off for the
/// call. When the limit is S + b in full, b is sent unchanged.
pub fn plan_summary_thinking(
    provider: &str,
    model: &str,
    effort: &str,
    limit: Option<u32>,
    text_tokens: u32,
) -> Thinking {
    let Some(class) = classify(effort) else {
        return Thinking::None;
    };
    if class == EffortClass::Off {
        return thinking_off(provider, model);
    }
    let Some(table) = table_budget(class) else {
        return Thinking::None;
    };
    if provider == "gemini" && gemini_has_thinking_levels(model) {
        return Thinking::Level("low");
    }
    if anthropic_adaptive(provider, model).is_some() {
        return Thinking::Adaptive("low");
    }
    let mut budget = table.min(SUMMARY_BUDGET_CAP);
    if provider == "anthropic" {
        if let Some(limit) = limit {
            let text = text_tokens.clamp(1, REPLY_MARGIN as u32);
            budget = budget.min(limit.saturating_sub(text));
        }
        if budget < ANTHROPIC_MIN_BUDGET {
            return Thinking::None;
        }
    }
    Thinking::Budget(budget)
}

/// The thinking budget a summary call adds to its reply limit (Rs = S + b): the numeric budget on
/// Anthropic and Gemini with a budget, and 4,096 on Chat Completions, Responses and Anthropic
/// adaptive thinking when an effort other than `none` is sent (their reasoning shares the reply
/// limit); zero otherwise (including a Gemini level model, where a level has no exact token budget).
/// An Anthropic model that thinks when no `thinking` field is sent gets the 4,096 with no effort
/// set too: its thinking comes out of the same `max_tokens`.
pub fn summary_budget_in_limit(provider: &str, model: &str, effort: Option<&str>) -> u32 {
    let Some(effort) = effort else {
        let thinks_unasked = provider == "anthropic"
            && anthropic_surface(model).thinking_off != AnthropicThinkingOff::Omit;
        return if thinks_unasked {
            SUMMARY_BUDGET_CAP
        } else {
            0
        };
    };
    match provider {
        "anthropic" | "gemini" => match plan_summary_thinking(provider, model, effort, None, 0) {
            Thinking::Budget(budget) => budget,
            Thinking::Adaptive(_) => SUMMARY_BUDGET_CAP,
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

    /// The levels of the providers' own pages, as the model table and the mapping above have them.
    #[test]
    fn a_model_is_offered_the_efforts_it_takes() {
        let of = |provider, model| offered(provider, model).map(|efforts| efforts.join(" "));
        for (provider, model, efforts) in [
            (
                "anthropic",
                "claude-opus-4-8",
                "default none low medium high xhigh max",
            ),
            (
                "anthropic",
                "claude-opus-4-6",
                "default none low medium high max",
            ),
            (
                "anthropic",
                "claude-haiku-4-5",
                "default none low medium high",
            ),
            // always thinks: `none` would be sent as `low`
            (
                "anthropic",
                "claude-mythos-preview",
                "default low medium high max",
            ),
            (
                "gemini",
                "gemini-2.5-flash-lite",
                "default none low medium high",
            ),
            ("gemini", "gemini-3.6-flash", "default none low medium high"),
            (
                "gemini",
                "gemini-3.1-pro-preview",
                "default low medium high",
            ),
        ] {
            assert_eq!(of(provider, model).as_deref(), Some(efforts), "{model}");
        }
        for (provider, model) in [
            ("anthropic", "a-model-of-tomorrow"),
            ("openai_chat", "gpt-4.1"),
            // another API in front of it takes what it wants
            ("openai_chat", "claude-opus-4-8"),
        ] {
            assert_eq!(of(provider, model), None, "{provider} {model}");
        }
    }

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
    fn gemini_effort_off_asks_for_the_least_thinking_each_model_takes() {
        let off = |model: &str| plan_turn_thinking("gemini", model, "off", Room::Limit(8_192));
        // level models cannot turn thinking off: `minimal` where the model takes it, else `low`
        for model in [
            "gemini-3-flash-preview",
            "gemini-3.1-flash-lite",
            "gemini-3.5-flash-lite",
            "gemini-3.6-flash",
            "gemini-helium",
            "models/gemini-3.6-flash",
            "google/gemini-3.6-flash",
        ] {
            assert_eq!(off(model), Thinking::LowestLevel("minimal"), "{model}");
            assert_eq!(
                plan_summary_thinking("gemini", model, "none", None, 0),
                Thinking::LowestLevel("minimal"),
                "{model}"
            );
        }
        for model in [
            "gemini-3.8-flash",
            "gemini-3.1-pro-preview",
            "gemini-4-neon",
            "gemini-4-carbon",
            "gemini-9-unknown",
        ] {
            assert_eq!(off(model), Thinking::LowestLevel("low"), "{model}");
        }
        // a budget of 0 turns thinking off on the 2.5 Flash family; 2.5 Pro cannot turn it off
        assert_eq!(off("gemini-2.5-flash"), Thinking::Disabled);
        assert_eq!(off("google/gemini-2.5-flash-lite"), Thinking::Disabled);
        assert_eq!(off("gemini-2.5-pro"), Thinking::None);
    }

    #[test]
    fn gemini_3_pro_takes_low_and_high_only() {
        for (effort, level) in [("low", "low"), ("medium", "high"), ("high", "high")] {
            assert_eq!(
                plan_turn_thinking("gemini", "gemini-3-pro-preview", effort, Room::Limit(8_192)),
                Thinking::Level(level),
                "{effort}"
            );
        }
        assert_eq!(
            plan_turn_thinking(
                "gemini",
                "gemini-3.1-pro-preview",
                "medium",
                Room::Limit(8_192)
            ),
            Thinking::Level("medium")
        );
    }

    #[test]
    fn a_gemini_name_without_a_version_number_takes_levels() {
        for model in [
            "gemini-helium",
            "models/gemini-helium",
            "gemini-flash-latest",
        ] {
            assert!(gemini_has_thinking_levels(model), "{model}");
            assert_eq!(
                plan_turn_thinking("gemini", model, "high", Room::Limit(8_192)),
                Thinking::Level("high"),
                "{model}"
            );
        }
        assert!(gemini_has_thinking_levels("google/gemini-3.6-flash"));
        assert!(!gemini_has_thinking_levels("google/gemini-2.5-flash"));
        assert!(!gemini_has_thinking_levels("gemini-2.0-flash"));
        assert!(!gemini_has_thinking_levels("gemma-3"));
    }

    #[test]
    fn a_gemini_flash_budget_stays_within_the_family_maximum() {
        for model in ["gemini-2.5-flash", "gemini-2.5-flash-lite-preview-09-2025"] {
            assert_eq!(
                plan_turn_thinking("gemini", model, "high", Room::Unbounded),
                Thinking::Budget(24_576),
                "{model}"
            );
            assert_eq!(
                plan_turn_thinking("gemini", model, "medium", Room::Unbounded),
                Thinking::Budget(16_384),
                "{model}"
            );
        }
        assert_eq!(
            plan_turn_thinking("gemini", "gemini-2.5-pro", "high", Room::Unbounded),
            Thinking::Budget(32_768)
        );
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
            plan_turn_thinking("anthropic", "claude-haiku-4-5", "high", Room::Limit(4_096)),
            Thinking::Budget(3_072)
        );
    }

    #[test]
    fn a_reply_limit_below_2048_skips_thinking() {
        for limit in [1_024, 2_047] {
            assert!(matches!(
                plan_turn_thinking("anthropic", "claude-haiku-4-5", "high", Room::Limit(limit)),
                Thinking::Skipped { .. }
            ));
        }
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-haiku-4-5", "low", Room::Limit(2_048)),
            Thinking::Budget(1_024)
        );
    }

    #[test]
    fn effort_off_and_default_send_no_thinking() {
        for effort in ["none", "off", "default"] {
            assert_eq!(
                plan_turn_thinking("anthropic", "claude-haiku-4-5", effort, Room::Limit(64_000)),
                Thinking::None
            );
        }
    }

    #[test]
    fn the_table_budget_applies_when_the_room_is_ample_or_unbounded() {
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-haiku-4-5", "minimal", Room::Unbounded),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            plan_turn_thinking(
                "anthropic",
                "claude-haiku-4-5",
                "medium",
                Room::Limit(64_000)
            ),
            Thinking::Budget(16_384)
        );
        assert_eq!(
            plan_turn_thinking("anthropic", "claude-haiku-4-5", "max", Room::Limit(64_000)),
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
    fn an_absurdly_large_window_leaves_the_whole_thinking_budget() {
        let budget = |room| plan_turn_thinking("gemini", "gemini-2.5-flash", "high", room);
        let whole = budget(Room::Unbounded);
        // a quarter of the first window, less the reply margin, is 2^32 + 100
        for window in [17_179_873_680, 1 << 63, u64::MAX] {
            for first in [true, false] {
                let room = room_without_limit(window, 10_000, first);
                assert_eq!(budget(Room::Computed(room)), whole, "{window} {first}");
            }
        }
        assert_eq!(budget(Room::Computed(i64::MAX)), whole);
        assert!(matches!(
            budget(Room::Computed(room_without_limit(100_000, u64::MAX, true))),
            Thinking::Skipped { .. }
        ));
        assert!(matches!(
            budget(Room::Computed(i64::MIN)),
            Thinking::Skipped { .. }
        ));
    }

    #[test]
    fn gemini_level_models_send_a_level_and_summary_calls_send_low() {
        assert_eq!(
            plan_turn_thinking("gemini", "gemini-3-flash", "xhigh", Room::Limit(8_192)),
            Thinking::Level("high")
        );
        assert_eq!(
            plan_summary_thinking("gemini", "gemini-3-flash", "high", None, 0),
            Thinking::Level("low")
        );
    }

    #[test]
    fn summary_budgets_are_capped_at_4096_and_unclamped() {
        assert_eq!(
            plan_summary_thinking("anthropic", "claude-haiku-4-5", "high", None, 0),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            plan_summary_thinking("gemini", "gemini-2.5-flash", "medium", None, 0),
            Thinking::Budget(4_096)
        );
        assert_eq!(
            summary_budget_in_limit("anthropic", "claude-haiku-4-5", Some("high")),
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

    #[test]
    fn anthropic_models_with_adaptive_thinking_get_an_effort_level_not_a_budget() {
        // every model from Claude 4.6 on, and an unknown name, takes adaptive thinking
        for model in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-4-6",
            "claude-next-unknown",
        ] {
            assert_eq!(
                plan_turn_thinking("anthropic", model, "medium", Room::Limit(64_000)),
                Thinking::Adaptive("medium"),
                "{model}"
            );
            assert_eq!(
                plan_summary_thinking("anthropic", model, "high", Some(8_192), 4_096),
                Thinking::Adaptive("low"),
                "{model}"
            );
            assert_eq!(
                summary_budget_in_limit("anthropic", model, Some("high")),
                SUMMARY_BUDGET_CAP,
                "{model}"
            );
        }
        // minimal -> low, xhigh only where the model takes it, max as written
        let level = |model: &str, effort: &str| {
            plan_turn_thinking("anthropic", model, effort, Room::Limit(64_000))
        };
        assert_eq!(
            level("claude-opus-5-5", "minimal"),
            Thinking::Adaptive("low")
        );
        assert_eq!(
            level("claude-opus-5-5", "xhigh"),
            Thinking::Adaptive("xhigh")
        );
        assert_eq!(
            level("claude-opus-4-6", "xhigh"),
            Thinking::Adaptive("high")
        );
        assert_eq!(level("claude-opus-4-6", "max"), Thinking::Adaptive("max"));
        assert_eq!(level("claude-opus-5-5", "default"), Thinking::None);
        // off: the least each model can be asked for
        assert_eq!(level("claude-opus-5-5", "off"), Thinking::Adaptive("low"));
        assert_eq!(level("claude-sonnet-5-5", "off"), Thinking::BetweenTools);
        assert_eq!(level("claude-sonnet-5", "none"), Thinking::Disabled);
        assert_eq!(level("claude-opus-4-7", "off"), Thinking::None);
        assert_eq!(level("claude-haiku-4-5", "none"), Thinking::None);
        assert_eq!(level("claude-unknown-9", "off"), Thinking::None);
        for model in ["claude-opus-5-5", "claude-sonnet-5", "claude-opus-4-7"] {
            assert_eq!(
                plan_summary_thinking("anthropic", model, "off", Some(8_000), 512),
                level(model, "off"),
                "{model}"
            );
        }
        // the room rule still applies
        assert!(matches!(
            plan_turn_thinking("anthropic", "claude-opus-5-5", "high", Room::Limit(1_500)),
            Thinking::Skipped { .. }
        ));
        // models without adaptive thinking keep budget_tokens
        for model in [
            "claude-haiku-4-5",
            "claude-opus-4-5-20251101",
            "claude-sonnet-4-5",
            "claude-opus-4-1",
        ] {
            assert_eq!(
                plan_turn_thinking("anthropic", model, "medium", Room::Limit(64_000)),
                Thinking::Budget(MEDIUM_BUDGET),
                "{model}"
            );
        }
    }

    #[test]
    fn an_anthropic_summary_budget_stays_below_the_limit_sent() {
        // room between S and S + b: the limit sent is the room, so the budget shrinks under it
        assert_eq!(
            plan_summary_thinking("anthropic", "claude-haiku-4-5", "high", Some(3_000), 512),
            Thinking::Budget(2_488)
        );
        // too little left for the 1,024 minimum: no thinking
        assert_eq!(
            plan_summary_thinking("anthropic", "claude-haiku-4-5", "high", Some(2_000), 4_096),
            Thinking::None
        );
        // ample room: the capped budget
        assert_eq!(
            plan_summary_thinking("anthropic", "claude-haiku-4-5", "high", Some(8_192), 4_096),
            Thinking::Budget(4_096)
        );
    }
}

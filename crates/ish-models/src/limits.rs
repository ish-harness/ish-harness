//! Built-in, no-network table of known models' limits.
//!
//! Used for context-window compaction triggers, reply-limit sizing and image
//! handling. Every figure below was read from the provider document listed in
//! the entry's `sources`. A figure the provider does not document is `None`;
//! unknown stays unknown. Models for which nothing could be verified are
//! omitted.
//!
//! Notation: providers write sizes as "1M", "128K", "200K". Anthropic's own
//! documents pair "200k tokens" with an exact `200000` budget, so its
//! `K`/`M` figures are read as decimal (1M = 1,000,000; 128K = 128,000;
//! 64K = 64,000). OpenAI and Google document exact counts, used verbatim.

/// Longest image side (px) assumed when a model's limits are unknown.
pub const UNKNOWN_IMAGE_MAX_EDGE_PX: u32 = 2048;
/// Per-image byte limit assumed when a model's limits are unknown.
pub const UNKNOWN_IMAGE_MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLimits {
    /// Longest side the provider accepts without resizing.
    pub max_edge_px: u32,
    /// Per-image upload limit.
    pub max_bytes: u64,
    /// Documented upper bound of input tokens one image can cost; `None` = not documented.
    pub max_tokens_per_image: Option<u32>,
    /// Lowercase formats: "png", "jpeg", "gif", "webp".
    pub accepted_formats: &'static [&'static str],
    pub max_images_per_request: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    /// "openai_chat" | "openai_responses" | "anthropic" | "gemini". Entries valid
    /// for both OpenAI wires list "openai".
    pub provider: &'static str,
    /// Exact id, or a prefix ending in '*'.
    pub model: &'static str,
    pub context_window: Option<u64>,
    /// The model's documented max output tokens.
    pub reply_limit: Option<u32>,
    /// Provider-documented per-message overhead (an upper bound); `None` when
    /// the provider documents none.
    pub framing_tokens_per_message: Option<u32>,
    pub vision: bool,
    /// `None` when not vision or the provider documents no usable per-image limits.
    pub images: Option<ImageLimits>,
    /// How an Anthropic model takes reasoning and tool choice; `None` for other providers.
    pub anthropic: Option<AnthropicSurface>,
    /// https URLs of the provider documents each figure comes from.
    pub sources: &'static [&'static str],
}

/// The request shape an Anthropic model takes for a reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicThinking {
    /// `thinking: {"type": "adaptive"}` with `output_config: {"effort": ...}`. `xhigh` says
    /// whether the model takes the `xhigh` level (Claude 4.7 and later); every adaptive model
    /// takes `low`, `medium`, `high` and `max`.
    Adaptive { xhigh: bool },
    /// `thinking: {"type": "enabled", "budget_tokens": N}` (models without adaptive thinking).
    Budget,
}

/// How effort `none` / `off` is sent to an Anthropic model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicThinkingOff {
    /// Send no `thinking` field: the model thinks only when asked to.
    Omit,
    /// `thinking: {"type": "disabled"}`: the model thinks unless told not to.
    Disabled,
    /// `thinking: {"type": "between_tools"}`: Claude Sonnet 5.5, which refuses `disabled`.
    BetweenTools,
    /// The model always thinks and refuses `disabled`: adaptive thinking at effort `low`, the
    /// least it can be asked for.
    LowEffort,
}

/// What an Anthropic model accepts beyond its limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicSurface {
    pub thinking: AnthropicThinking,
    /// Whether `tool_choice` `{"type": "tool"}` / `{"type": "any"}` is accepted. Some models
    /// return a 400 for it on every request.
    pub forced_tool_choice: bool,
    /// How effort `none` / `off` is sent.
    pub thinking_off: AnthropicThinkingOff,
    /// Whether a `temperature` other than 1 is accepted while thinking is off (models before
    /// Claude 4.7). No model accepts one with thinking on, and the models from Claude 4.7 on
    /// accept none at all.
    pub temperature_without_thinking: bool,
    /// Whether the API checks that the history before a thinking block is the one it was produced
    /// after. Then a block whose history was rewritten is refused, or read and billed although it
    /// is about something else; the other models read it as before.
    pub checks_thinking_prefix: bool,
}

/// The rule for an Anthropic model name the table does not know: adaptive thinking with every
/// effort level, no forced tool choice, and no `thinking` field for effort `none` / `off`. Every
/// model released since adaptive thinking appeared takes it, the ones from Claude 4.7 on reject
/// `budget_tokens` and take `xhigh`, and the newest reject a forced tool choice and
/// `"disabled"`, while `auto` and a request without `thinking` work on every model. The newest
/// also check what comes before a thinking block. A model older
/// than the table (all of them retired on the Claude API) is the only kind this rule gets wrong.
pub const UNKNOWN_ANTHROPIC: AnthropicSurface = AnthropicSurface {
    thinking: AnthropicThinking::Adaptive { xhigh: true },
    forced_tool_choice: false,
    thinking_off: AnthropicThinkingOff::Omit,
    temperature_without_thinking: false,
    checks_thinking_prefix: true,
};

/// The Anthropic surface of `model`: its table entry, else for a Claude 3 name that of the
/// models without adaptive thinking, else [`UNKNOWN_ANTHROPIC`].
pub fn anthropic_surface(model: &str) -> AnthropicSurface {
    lookup(model)
        .and_then(|entry| entry.anthropic)
        .unwrap_or_else(|| {
            if normalize(model).starts_with("claude-3") {
                BUDGET
            } else {
                UNKNOWN_ANTHROPIC
            }
        })
}

/// Whether an Anthropic model accepts `temperature` in a request without thinking. The models
/// from Claude Opus 4.7 on, and Claude Mythos Preview, accept only 1, with or without thinking;
/// Claude 4.6 and 4.5 accept 0 to 1 without thinking. A Claude name the table does not have is
/// read as a current model (only 1) unless it is a Claude 3 name; a name that is not a Claude model's (another vendor's model
/// behind the Messages protocol) takes the temperature as set.
pub fn anthropic_takes_temperature(model: &str, temperature: f64) -> bool {
    if temperature == 1.0 {
        return true;
    }
    let listed = lookup(model).and_then(|entry| entry.anthropic).is_some();
    let claude = model.to_ascii_lowercase().contains("claude");
    (!listed && !claude) || anthropic_surface(model).temperature_without_thinking
}

// ---------------------------------------------------------------------------
// Anthropic
//
// Sources read:
//  - models overview: context window and max output per model id
//  - vision guide: formats, per-image size, image count per request, resolution
//    tiers (long edge + visual-token cap per image)
//
// Per-image bytes: the guide gives 10 MB *base64-encoded* on the Claude API (5 MB on
// Amazon Bedrock). Raw bytes are bounded by 10 MB * 3/4 = 7_500_000 (decimal MB, the
// conservative reading), which is the figure used here.
// Image count: 600 per request, 100 for models with a 200k-token context window.
// Resolution tiers: "Claude 4.7 and later" = 2,576 px long edge / 4,784 visual
// tokens; all other models = 1,568 px / 1,568 visual tokens.
// Framing: Anthropic documents no per-message overhead -> None.
// ---------------------------------------------------------------------------

const CLAUDE_SRC: &[&str] = &[
    "https://platform.claude.com/docs/en/models/overview",
    "https://platform.claude.com/docs/en/build-with-claude/vision",
    "https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration",
    "https://platform.claude.com/docs/en/build-with-claude/effort",
    "https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools",
    "https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks",
];

const IMAGE_FORMATS_4: &[&str] = &["png", "jpeg", "gif", "webp"];

/// High-resolution tier (Claude 4.7 and later), 1M-context models: 600 images.
const CLAUDE_HIRES: ImageLimits = ImageLimits {
    max_edge_px: 2576,
    max_bytes: 7_500_000,
    max_tokens_per_image: Some(4784),
    accepted_formats: IMAGE_FORMATS_4,
    max_images_per_request: Some(600),
};
/// Standard tier, 1M-context models: 600 images.
const CLAUDE_STD_1M: ImageLimits = ImageLimits {
    max_edge_px: 1568,
    max_bytes: 7_500_000,
    max_tokens_per_image: Some(1568),
    accepted_formats: IMAGE_FORMATS_4,
    max_images_per_request: Some(600),
};
/// Standard tier, 200k-context models: 100 images.
const CLAUDE_STD_200K: ImageLimits = ImageLimits {
    max_edge_px: 1568,
    max_bytes: 7_500_000,
    max_tokens_per_image: Some(1568),
    accepted_formats: IMAGE_FORMATS_4,
    max_images_per_request: Some(100),
};

// Thinking, tool choice and sampling: the thinking configuration page ("Thinking types by model":
// which models take `"adaptive"`, which `"enabled"` with `budget_tokens`, which think when the
// field is left out and which accept `"disabled"`), the effort page (`xhigh` on Claude 4.7 and
// later only), the tool definition page ("Forcing tool use": the models that return a 400 for
// `tool_choice` `tool` / `any`), the Messages reference (`temperature` with thinking) and the page
// on prefix checks (the models "with preserved thinking" check what comes before a block).
const fn surface(
    thinking: AnthropicThinking,
    forced_tool_choice: bool,
    thinking_off: AnthropicThinkingOff,
    temperature_without_thinking: bool,
) -> AnthropicSurface {
    AnthropicSurface {
        thinking,
        forced_tool_choice,
        thinking_off,
        temperature_without_thinking,
        checks_thinking_prefix: false,
    }
}
const fn checking_prefix(surface: AnthropicSurface) -> AnthropicSurface {
    AnthropicSurface {
        checks_thinking_prefix: true,
        ..surface
    }
}
const ADAPTIVE: AnthropicThinking = AnthropicThinking::Adaptive { xhigh: true };
const ADAPTIVE_NO_XHIGH: AnthropicThinking = AnthropicThinking::Adaptive { xhigh: false };
/// Always thinks, refuses `disabled` and a forced tool choice.
const ALWAYS_THINKS: AnthropicSurface = checking_prefix(surface(
    ADAPTIVE,
    false,
    AnthropicThinkingOff::LowEffort,
    false,
));
/// Always thinks and refuses `disabled`; a forced tool choice is accepted.
const ALWAYS_THINKS_FORCED: AnthropicSurface =
    surface(ADAPTIVE, true, AnthropicThinkingOff::LowEffort, false);
/// Claude Mythos Preview: always thinks and refuses `disabled`, no `xhigh`; a forced tool choice
/// is accepted.
const ALWAYS_THINKS_NO_XHIGH: AnthropicSurface = surface(
    ADAPTIVE_NO_XHIGH,
    true,
    AnthropicThinkingOff::LowEffort,
    false,
);
/// Claude Sonnet 5.5: thinks unless sent `between_tools`.
const THINKS_BETWEEN_TOOLS: AnthropicSurface = checking_prefix(surface(
    ADAPTIVE,
    false,
    AnthropicThinkingOff::BetweenTools,
    false,
));
/// Thinks unless sent `disabled`.
const THINKS_BY_DEFAULT: AnthropicSurface =
    surface(ADAPTIVE, true, AnthropicThinkingOff::Disabled, false);
/// Claude Opus 4.8 and 4.7: adaptive thinking when asked.
const THINKS_ON_REQUEST: AnthropicSurface =
    surface(ADAPTIVE, true, AnthropicThinkingOff::Omit, false);
/// Claude 4.6: adaptive thinking when asked, no `xhigh`, a free temperature without thinking.
const CLAUDE_4_6: AnthropicSurface =
    surface(ADAPTIVE_NO_XHIGH, true, AnthropicThinkingOff::Omit, true);
/// Models without adaptive thinking: `budget_tokens` when asked.
const BUDGET: AnthropicSurface = surface(
    AnthropicThinking::Budget,
    true,
    AnthropicThinkingOff::Omit,
    true,
);

macro_rules! claude {
    ($id:expr, $ctx:expr, $out:expr, $img:expr, $surface:expr) => {
        ModelLimits {
            provider: "anthropic",
            model: $id,
            context_window: Some($ctx),
            reply_limit: Some($out),
            framing_tokens_per_message: None,
            vision: true,
            images: Some($img),
            anthropic: Some($surface),
            sources: CLAUDE_SRC,
        }
    };
}

// ---------------------------------------------------------------------------
// OpenAI
//
// Sources read: each model's page on developers.openai.com (context window,
// max output tokens, input modalities).
//
// Framing: the token-counting cookbook documents 3 tokens per message (plus 1
// when a message carries a `name`) for gpt-4o and gpt-4o-mini snapshots; the
// reply-priming 3 tokens are per request, not per message. It documents nothing
// for other model ids -> None. The cookbook calls its counts estimates.
//
// Images: the OpenAI vision guide documents image token rules and a 512 MB total
// payload per request, but NO per-image byte limit and no per-image maximum
// token count. `ImageLimits.max_bytes` cannot be filled from a source, so
// `images` is None for every OpenAI entry (callers fall back to the UNKNOWN_*
// defaults). `vision` is true where the model page lists image input.
// ---------------------------------------------------------------------------

const OPENAI_COOKBOOK: &str =
    "https://developers.openai.com/cookbook/examples/how_to_count_tokens_with_tiktoken";

macro_rules! openai {
    ($id:expr, $ctx:expr, $out:expr, $framing:expr, $src:expr) => {
        ModelLimits {
            provider: "openai",
            model: $id,
            context_window: Some($ctx),
            reply_limit: Some($out),
            framing_tokens_per_message: $framing,
            vision: true,
            images: None,
            anthropic: None,
            sources: $src,
        }
    };
}

// ---------------------------------------------------------------------------
// Gemini
//
// Sources read: each model's page on aistudio.google.com (token limits, supported
// inputs) and the image-understanding guide. The guide documents 3,600 images per
// request, an inline total-request limit of 20 MB and 258 tokens per small image /
// 258 per 768 px tile, but no per-image byte or pixel limit, so `images` is None.
// Framing: not documented -> None.
// ---------------------------------------------------------------------------

macro_rules! gemini {
    ($id:expr, $src:expr) => {
        ModelLimits {
            provider: "gemini",
            model: $id,
            context_window: Some(1_048_576),
            reply_limit: Some(65_536),
            framing_tokens_per_message: None,
            vision: true,
            images: None,
            anthropic: None,
            sources: $src,
        }
    };
}

pub static TABLE: &[ModelLimits] = &[
    // ---- Anthropic: 1M context, 128K output, high-resolution images ----
    claude!(
        "claude-fable-5-2",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-mythos-5-2",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-fable-5-1",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-mythos-5-1",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-fable-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS_FORCED
    ),
    claude!(
        "claude-mythos-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS_FORCED
    ),
    claude!(
        "claude-opus-5-6",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-opus-5-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-opus-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        THINKS_BY_DEFAULT
    ),
    claude!(
        "claude-opus-4-8",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        THINKS_ON_REQUEST
    ),
    claude!(
        "claude-opus-4-7",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        THINKS_ON_REQUEST
    ),
    claude!(
        "claude-sonnet-5-6",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        ALWAYS_THINKS
    ),
    claude!(
        "claude-sonnet-5-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        THINKS_BETWEEN_TOOLS
    ),
    claude!(
        "claude-sonnet-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        THINKS_BY_DEFAULT
    ),
    claude!(
        "claude-haiku-5-5",
        1_000_000,
        128_000,
        CLAUDE_HIRES,
        checking_prefix(THINKS_BY_DEFAULT)
    ),
    // ---- Anthropic: 1M context, 128K output, standard-resolution images ----
    claude!(
        "claude-opus-4-6",
        1_000_000,
        128_000,
        CLAUDE_STD_1M,
        CLAUDE_4_6
    ),
    claude!(
        "claude-sonnet-4-6",
        1_000_000,
        128_000,
        CLAUDE_STD_1M,
        CLAUDE_4_6
    ),
    // ---- Anthropic: 200K context, 64K output (dated snapshots covered by prefix) ----
    claude!("claude-opus-4-5*", 200_000, 64_000, CLAUDE_STD_200K, BUDGET),
    claude!(
        "claude-haiku-4-5*",
        200_000,
        64_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    // ---- Anthropic: Claude Mythos Preview (deprecated). The models overview has no row for it:
    // the output limit and the thinking surface are from the thinking configuration page, the
    // effort levels (`max`, no `xhigh`) from the effort page. Its context window and image
    // limits are not documented, so they stay unknown as for a name the table does not have.
    ModelLimits {
        provider: "anthropic",
        model: "claude-mythos-preview",
        context_window: None,
        reply_limit: Some(128_000),
        framing_tokens_per_message: None,
        vision: false,
        images: None,
        anthropic: Some(ALWAYS_THINKS_NO_XHIGH),
        sources: &[
            "https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration",
            "https://platform.claude.com/docs/en/build-with-claude/effort",
            "https://platform.claude.com/docs/en/about-claude/model-deprecations",
        ],
    },
    // ---- Anthropic: retired on the Claude API, still served by some cloud platforms ----
    claude!(
        "claude-sonnet-4-5",
        200_000,
        64_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    claude!(
        "claude-sonnet-4-5-20*",
        200_000,
        64_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    claude!("claude-opus-4-1", 200_000, 32_000, CLAUDE_STD_200K, BUDGET),
    claude!(
        "claude-opus-4-1-20*",
        200_000,
        32_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    claude!("claude-opus-4-0", 200_000, 32_000, CLAUDE_STD_200K, BUDGET),
    claude!(
        "claude-opus-4-20*",
        200_000,
        32_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    claude!(
        "claude-sonnet-4-0",
        200_000,
        64_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    claude!(
        "claude-sonnet-4-20*",
        200_000,
        64_000,
        CLAUDE_STD_200K,
        BUDGET
    ),
    // ---- OpenAI: GPT-6 family (1,050,000 / 128,000, text+image input) ----
    openai!(
        "gpt-6.3-astra",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-6.3-astra"]
    ),
    openai!(
        "gpt-6.2-sol",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-6.2-sol"]
    ),
    openai!(
        "gpt-6.1-terra",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-6.1-terra"]
    ),
    openai!(
        "gpt-6-luna",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-6-luna"]
    ),
    // ---- OpenAI: GPT-5.x ----
    openai!(
        "gpt-5.5",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5.5"]
    ),
    openai!(
        "gpt-5.5-20*",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5.5"]
    ),
    openai!(
        "gpt-5.4",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5.4"]
    ),
    openai!(
        "gpt-5.4-20*",
        1_050_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5.4"]
    ),
    openai!(
        "gpt-5",
        400_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5"]
    ),
    openai!(
        "gpt-5-20*",
        400_000,
        128_000,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-5"]
    ),
    // ---- OpenAI: GPT-4.1 ----
    openai!(
        "gpt-4.1",
        1_047_576,
        32_768,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-4.1"]
    ),
    openai!(
        "gpt-4.1-20*",
        1_047_576,
        32_768,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-4.1"]
    ),
    openai!(
        "gpt-4.1-mini",
        1_047_576,
        32_768,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-4.1-mini"]
    ),
    openai!(
        "gpt-4.1-mini-20*",
        1_047_576,
        32_768,
        None,
        &["https://developers.openai.com/api/docs/models/gpt-4.1-mini"]
    ),
    // ---- OpenAI: GPT-4o (framing 3 per message documented in the cookbook) ----
    openai!(
        "gpt-4o",
        128_000,
        16_384,
        Some(3),
        &[
            "https://developers.openai.com/api/docs/models/gpt-4o",
            OPENAI_COOKBOOK,
        ]
    ),
    openai!(
        "gpt-4o-20*",
        128_000,
        16_384,
        Some(3),
        &[
            "https://developers.openai.com/api/docs/models/gpt-4o",
            OPENAI_COOKBOOK,
        ]
    ),
    openai!(
        "gpt-4o-mini",
        128_000,
        16_384,
        Some(3),
        &[
            "https://developers.openai.com/api/docs/models/gpt-4o-mini",
            OPENAI_COOKBOOK,
        ]
    ),
    openai!(
        "gpt-4o-mini-20*",
        128_000,
        16_384,
        Some(3),
        &[
            "https://developers.openai.com/api/docs/models/gpt-4o-mini",
            OPENAI_COOKBOOK,
        ]
    ),
    // ---- OpenAI: o-series ----
    openai!(
        "o3",
        200_000,
        100_000,
        None,
        &["https://developers.openai.com/api/docs/models/o3"]
    ),
    openai!(
        "o3-20*",
        200_000,
        100_000,
        None,
        &["https://developers.openai.com/api/docs/models/o3"]
    ),
    openai!(
        "o4-mini",
        200_000,
        100_000,
        None,
        &["https://developers.openai.com/api/docs/models/o4-mini"]
    ),
    openai!(
        "o4-mini-20*",
        200_000,
        100_000,
        None,
        &["https://developers.openai.com/api/docs/models/o4-mini"]
    ),
    // ---- Gemini (input limit 1,048,576, output limit 65,536, image input) ----
    gemini!(
        "gemini-3.8-flash",
        &["https://aistudio.google.com/docs/models/gemini-3.8-flash"]
    ),
    gemini!(
        "gemini-3.6-flash",
        &["https://aistudio.google.com/docs/models/gemini-3.6-flash"]
    ),
    gemini!(
        "gemini-3.5-flash-lite",
        &["https://aistudio.google.com/docs/models/gemini-3.5-flash-lite"]
    ),
    gemini!(
        "gemini-3.1-pro-preview",
        &["https://aistudio.google.com/docs/models/gemini-3.1-pro-preview"]
    ),
    gemini!(
        "gemini-3.1-flash-lite",
        &["https://aistudio.google.com/docs/models/gemini-3.1-flash-lite"]
    ),
    gemini!(
        "gemini-3-flash-preview",
        &["https://aistudio.google.com/docs/models/gemini-3-flash-preview"]
    ),
    gemini!(
        "gemini-2.5-flash-lite",
        &["https://aistudio.google.com/docs/models/gemini-2.5-flash-lite"]
    ),
];

/// Normalised model name: lowercase, with any `provider/` or `models/` path prefix removed, and a
/// cloud platform's spelling of an Anthropic model brought back to the model's own id: Amazon
/// Bedrock's `[region.]anthropic.<id>-v<N>[:<M>]` and Google Cloud's `<id>@<date>` /
/// `<id>@default`.
pub(crate) fn normalize(model: &str) -> String {
    let m = model.trim();
    let base = m.rsplit('/').next().unwrap_or(m).to_ascii_lowercase();
    let bedrock = base.strip_prefix("anthropic.").or_else(|| {
        let (region, rest) = base.split_once(".anthropic.")?;
        (!region.is_empty() && region.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
            .then_some(rest)
    });
    if let Some(id) = bedrock {
        // `-v1:0`, `-v2`
        let version = id.rfind("-v").filter(|at| {
            let digits = id[at + 2..].split(':').collect::<Vec<_>>();
            digits.len() <= 2
                && digits
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
        return id[..version.unwrap_or(id.len())].to_string();
    }
    if let Some((id, version)) = base.split_once('@') {
        return if !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) {
            format!("{id}-{version}")
        } else {
            id.to_string()
        };
    }
    base
}

/// Longest matching entry wins: an exact match beats any prefix, a longer prefix
/// beats a shorter one. A name with no entry that ends in a release date (`-YYYYMMDD`) or in
/// `-latest` takes the entry of the name before it: a dated form of a model is that model.
pub fn lookup(model: &str) -> Option<&'static ModelLimits> {
    lookup_in(TABLE, model)
}

fn lookup_in(table: &'static [ModelLimits], model: &str) -> Option<&'static ModelLimits> {
    let name = normalize(model);
    if name.is_empty() {
        return None;
    }
    find(table, &name).or_else(|| {
        let undated = name.strip_suffix("-latest").or_else(|| {
            let (base, date) = name.rsplit_once('-')?;
            (date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())).then_some(base)
        })?;
        find(table, undated)
    })
}

fn find(table: &'static [ModelLimits], name: &str) -> Option<&'static ModelLimits> {
    let mut best: Option<(&'static ModelLimits, usize)> = None;
    for entry in table {
        match entry.model.strip_suffix('*') {
            None => {
                if entry.model == name {
                    return Some(entry);
                }
            }
            Some(prefix) => {
                if name.starts_with(prefix) && best.is_none_or(|(_, len)| prefix.len() > len) {
                    best = Some((entry, prefix.len()));
                }
            }
        }
    }
    best.map(|(e, _)| e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn exact_match() {
        let e = lookup("claude-sonnet-5-5").unwrap();
        assert_eq!(e.model, "claude-sonnet-5-5");
        assert_eq!(e.context_window, Some(1_000_000));
        assert_eq!(e.reply_limit, Some(128_000));
        let g = lookup("gpt-4.1").unwrap();
        assert_eq!(g.context_window, Some(1_047_576));
    }

    #[test]
    fn prefix_match_dated_snapshot() {
        let e = lookup("claude-haiku-4-5-20251001").unwrap();
        assert_eq!(e.model, "claude-haiku-4-5*");
        assert_eq!(e.reply_limit, Some(64_000));
        assert_eq!(lookup("gpt-4o-2024-08-06").unwrap().model, "gpt-4o-20*");
    }

    #[test]
    fn every_model_the_provider_still_serves_has_a_row() {
        // the ids of the models overview and the deprecations page that are not retired, and
        // those retired on the Claude API that a cloud platform still serves
        for id in [
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-fable-5-1",
            "claude-mythos-5-1",
            "claude-fable-5",
            "claude-mythos-5",
            "claude-mythos-preview",
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-opus-4-5-20251101",
            "claude-opus-4-5",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
            "claude-haiku-4-5-20251001",
            "claude-haiku-4-5",
            "claude-opus-4-1-20250805",
            "claude-opus-4-20250514",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-5",
            "claude-sonnet-4-20250514",
        ] {
            let entry = lookup(id).unwrap_or_else(|| panic!("{id} has no row"));
            assert!(entry.anthropic.is_some(), "{id}");
        }
    }

    #[test]
    fn a_cloud_platform_spelling_of_a_model_finds_its_row() {
        for (name, row) in [
            // Amazon Bedrock model ids and inference profiles
            (
                "anthropic.claude-haiku-4-5-20251001-v1:0",
                "claude-haiku-4-5*",
            ),
            (
                "us.anthropic.claude-haiku-4-5-20251001-v1:0",
                "claude-haiku-4-5*",
            ),
            (
                "global.anthropic.claude-sonnet-4-5-20250929-v1:0",
                "claude-sonnet-4-5-20*",
            ),
            (
                "eu.anthropic.claude-opus-4-1-20250805-v1:0",
                "claude-opus-4-1-20*",
            ),
            ("us.anthropic.claude-opus-5-5-v1", "claude-opus-5-5"),
            (
                "bedrock/us.anthropic.claude-opus-4-8-v1:0",
                "claude-opus-4-8",
            ),
            // Google Cloud writes the date after `@`
            ("claude-sonnet-4-5@20250929", "claude-sonnet-4-5-20*"),
            ("claude-opus-4-1@20250805", "claude-opus-4-1-20*"),
            ("claude-sonnet-4@20250514", "claude-sonnet-4-20*"),
            ("claude-opus-5-5@default", "claude-opus-5-5"),
            // a gateway's provider prefix
            ("anthropic/claude-opus-5-5", "claude-opus-5-5"),
            ("models/gemini-2.5-flash-lite", "gemini-2.5-flash-lite"),
        ] {
            assert_eq!(
                lookup(name)
                    .unwrap_or_else(|| panic!("{name}: no row"))
                    .model,
                row,
                "{name}"
            );
        }
        // a budget-only model keeps its thinking shape under its cloud name
        assert_eq!(
            anthropic_surface("us.anthropic.claude-haiku-4-5-20251001-v1:0").thinking,
            AnthropicThinking::Budget
        );
        // nothing else is cut from a name
        assert!(lookup("claude-v1").is_none());
        assert!(lookup("my-model-v2").is_none());
    }

    #[test]
    fn a_dated_or_latest_form_of_a_model_takes_the_models_row() {
        for (name, row) in [
            ("claude-opus-4-6-20260205", "claude-opus-4-6"),
            ("claude-sonnet-5-5-20260801", "claude-sonnet-5-5"),
            ("claude-opus-4-8-latest", "claude-opus-4-8"),
            (
                "us.anthropic.claude-opus-4-6-20260205-v1:0",
                "claude-opus-4-6",
            ),
            ("claude-sonnet-4-6@20260115", "claude-sonnet-4-6"),
            // a row of its own still wins
            ("claude-opus-4-20250514", "claude-opus-4-20*"),
            ("claude-opus-4-5-20251101", "claude-opus-4-5*"),
        ] {
            assert_eq!(
                lookup(name)
                    .unwrap_or_else(|| panic!("{name}: no row"))
                    .model,
                row,
                "{name}"
            );
        }
        // the row decides the request shape: no `xhigh` on Claude Opus 4.6 under a dated name
        assert_eq!(
            anthropic_surface("claude-opus-4-6-20260205").thinking,
            AnthropicThinking::Adaptive { xhigh: false }
        );
        // a model without a row has none under a dated name either
        assert!(lookup("claude-opus-9-20270101").is_none());
        assert!(lookup("claude-opus-4-6-2026").is_none());
        assert!(lookup("claude-opus-4-6-preview").is_none());
    }

    #[test]
    fn exact_beats_prefix_and_longer_prefix_beats_shorter() {
        // exact "gpt-4o" must not be shadowed by the "gpt-4o-20*" prefix
        assert_eq!(lookup("gpt-4o").unwrap().model, "gpt-4o");
        // "gpt-4o-mini-2024-07-18" matches only the mini prefix, not "gpt-4o-20*"
        assert_eq!(
            lookup("gpt-4o-mini-2024-07-18").unwrap().model,
            "gpt-4o-mini-20*"
        );
        // "claude-opus-5-5" is exact and must not fall to any "claude-opus-5" handling
        assert_eq!(lookup("claude-opus-5-5").unwrap().model, "claude-opus-5-5");
        assert_eq!(
            lookup("gpt-4.1-mini-2025-04-14").unwrap().model,
            "gpt-4.1-mini-20*"
        );
        assert_eq!(lookup("gpt-4.1-2025-04-14").unwrap().model, "gpt-4.1-20*");
    }

    #[test]
    fn longest_prefix_with_synthetic_table() {
        static SYN: &[ModelLimits] = &[
            ModelLimits {
                model: "a*",
                ..TABLE[0]
            },
            ModelLimits {
                model: "abc*",
                ..TABLE[0]
            },
            ModelLimits {
                model: "ab*",
                ..TABLE[0]
            },
            ModelLimits {
                model: "abcd",
                ..TABLE[0]
            },
        ];
        assert_eq!(lookup_in(SYN, "abcx").unwrap().model, "abc*");
        assert_eq!(lookup_in(SYN, "abx").unwrap().model, "ab*");
        assert_eq!(lookup_in(SYN, "ax").unwrap().model, "a*");
        assert_eq!(lookup_in(SYN, "ABCD").unwrap().model, "abcd");
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(
            lookup("Claude-Sonnet-5-5").unwrap().model,
            "claude-sonnet-5-5"
        );
        assert_eq!(lookup("GPT-4O-2024-08-06").unwrap().model, "gpt-4o-20*");
    }

    #[test]
    fn provider_and_models_prefix_stripped() {
        assert_eq!(lookup("openai/gpt-4o").unwrap().model, "gpt-4o");
        assert_eq!(
            lookup("anthropic/claude-opus-4-6").unwrap().model,
            "claude-opus-4-6"
        );
        assert_eq!(
            lookup("models/gemini-3.8-flash").unwrap().model,
            "gemini-3.8-flash"
        );
    }

    #[test]
    fn unknown_is_none() {
        assert!(lookup("").is_none());
        assert!(lookup("totally-unknown-model").is_none());
        assert!(lookup("gpt-4").is_none());
        assert!(lookup("claude-opus-5-9").is_none());
        assert!(lookup("o").is_none());
    }

    #[test]
    fn every_entry_has_https_sources() {
        for e in TABLE {
            assert!(!e.sources.is_empty(), "{} has no source", e.model);
            for s in e.sources {
                assert!(s.starts_with("https://"), "{}: bad source {s}", e.model);
            }
        }
    }

    #[test]
    fn no_duplicate_models() {
        let mut seen = HashSet::new();
        for e in TABLE {
            assert!(seen.insert(e.model), "duplicate entry {}", e.model);
            assert_eq!(
                e.model,
                e.model.to_ascii_lowercase(),
                "{} not lowercase",
                e.model
            );
        }
    }

    #[test]
    fn providers_are_known() {
        for e in TABLE {
            assert!(
                [
                    "openai",
                    "openai_chat",
                    "openai_responses",
                    "anthropic",
                    "gemini"
                ]
                .contains(&e.provider),
                "{}: bad provider {}",
                e.model,
                e.provider
            );
        }
    }

    #[test]
    fn images_only_for_vision_models() {
        for e in TABLE {
            if e.images.is_some() {
                assert!(e.vision, "{} has image limits but is not vision", e.model);
            }
            if let Some(i) = e.images {
                assert!(i.max_edge_px > 0 && i.max_bytes > 0, "{}", e.model);
                assert!(!i.accepted_formats.is_empty(), "{}", e.model);
                for f in i.accepted_formats {
                    assert_eq!(*f, f.to_ascii_lowercase());
                }
            }
        }
    }

    #[test]
    fn reply_limit_not_above_context_window() {
        for e in TABLE {
            if let (Some(ctx), Some(reply)) = (e.context_window, e.reply_limit) {
                assert!(
                    u64::from(reply) <= ctx,
                    "{}: reply {reply} > ctx {ctx}",
                    e.model
                );
            }
        }
    }

    #[test]
    fn framing_only_where_documented() {
        assert_eq!(
            lookup("gpt-4o").unwrap().framing_tokens_per_message,
            Some(3)
        );
        assert_eq!(lookup("gpt-5").unwrap().framing_tokens_per_message, None);
        assert_eq!(
            lookup("claude-opus-4-6")
                .unwrap()
                .framing_tokens_per_message,
            None
        );
    }

    #[test]
    fn anthropic_image_tiers() {
        let hi = lookup("claude-opus-4-8").unwrap().images.unwrap();
        assert_eq!(
            (hi.max_edge_px, hi.max_tokens_per_image),
            (2576, Some(4784))
        );
        let std = lookup("claude-sonnet-4-6").unwrap().images.unwrap();
        assert_eq!(
            (std.max_edge_px, std.max_tokens_per_image),
            (1568, Some(1568))
        );
        let small = lookup("claude-opus-4-5-20251101").unwrap().images.unwrap();
        assert_eq!(small.max_images_per_request, Some(100));
    }

    #[test]
    fn unknown_image_defaults() {
        assert_eq!(UNKNOWN_IMAGE_MAX_EDGE_PX, 2048);
        assert_eq!(UNKNOWN_IMAGE_MAX_BYTES, 5_242_880);
    }
}

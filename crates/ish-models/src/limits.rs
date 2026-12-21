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
    /// https URLs of the provider documents each figure comes from.
    pub sources: &'static [&'static str],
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

macro_rules! claude {
    ($id:expr, $ctx:expr, $out:expr, $img:expr) => {
        ModelLimits {
            provider: "anthropic",
            model: $id,
            context_window: Some($ctx),
            reply_limit: Some($out),
            framing_tokens_per_message: None,
            vision: true,
            images: Some($img),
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
            sources: $src,
        }
    };
}

pub static TABLE: &[ModelLimits] = &[
    // ---- Anthropic: 1M context, 128K output, high-resolution images ----
    claude!("claude-fable-5-2", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-fable-5-1", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-fable-5", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-opus-5-5", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-opus-5", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-opus-4-8", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-opus-4-7", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-sonnet-5-5", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-sonnet-5", 1_000_000, 128_000, CLAUDE_HIRES),
    claude!("claude-haiku-5-5", 1_000_000, 128_000, CLAUDE_HIRES),
    // ---- Anthropic: 1M context, 128K output, standard-resolution images ----
    claude!("claude-opus-4-6", 1_000_000, 128_000, CLAUDE_STD_1M),
    claude!("claude-sonnet-4-6", 1_000_000, 128_000, CLAUDE_STD_1M),
    // ---- Anthropic: 200K context, 64K output (dated snapshots covered by prefix) ----
    claude!("claude-opus-4-5*", 200_000, 64_000, CLAUDE_STD_200K),
    claude!("claude-haiku-4-5*", 200_000, 64_000, CLAUDE_STD_200K),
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

/// Normalised model name: lowercase, with any `provider/` or `models/` path prefix removed.
fn normalize(model: &str) -> String {
    let m = model.trim();
    let base = m.rsplit('/').next().unwrap_or(m);
    base.to_ascii_lowercase()
}

/// Longest matching entry wins: an exact match beats any prefix, a longer prefix
/// beats a shorter one.
pub fn lookup(model: &str) -> Option<&'static ModelLimits> {
    lookup_in(TABLE, model)
}

fn lookup_in(table: &'static [ModelLimits], model: &str) -> Option<&'static ModelLimits> {
    let name = normalize(model);
    if name.is_empty() {
        return None;
    }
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

//! The context limit holds for a provider whose tokenizer is as unhelpful as it can be: what it
//! reported so far (four bytes a token) says nothing about the text that comes next (one byte a
//! token: a run of `#`, CJK, emoji), and an image costs the most its model documents. The scripted provider counts every request itself, tools and framing included, and
//! refuses one whose prompt and granted reply do not fit its window, as a real one does.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use async_trait::async_trait;
use ish_data_plane::barrier::ArtifactBarrierConfig;
use ish_data_plane::types::{ChatMessage, MessagePart, ModelResponse, StopReason, ToolCall};
use ish_engine::{CoreRunner, RunnerConfig, ToolBackend};
use ish_models::limits::{lookup, TABLE};
use ish_models::reply_limit::{plan_reply_limit, summary_reply_limit, LimitInputs, ReplyLimit};
use ish_models::{
    CallKind, ModelBackend, ModelCallOptions, ModelError, ModelEvent, ModelReply, ResolvedLimits,
};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::Arc;

/// Text of this character, and any text outside ASCII, costs one token a byte; any other text one
/// token per four bytes.
const DENSE: char = '#';

/// A one-pixel PNG, in base64.
const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// What an image costs where no maximum is documented.
const UNDOCUMENTED_IMAGE_TOKENS: u64 = 3_000;

fn text_tokens(text: &str) -> u64 {
    let dense = text
        .bytes()
        .filter(|b| *b == DENSE as u8 || !b.is_ascii())
        .count() as u64;
    dense + (text.len() as u64 - dense).div_ceil(4)
}

#[derive(Default)]
struct Log {
    /// `(prompt + granted reply, whether it was a summary call)` of every request.
    requests: Vec<(u64, bool)>,
    /// `(what the provider counted, what the loop had counted)` of the prompt of every request.
    prompts: Vec<(u64, u64)>,
    refused: usize,
    /// Requests whose count the loop put below what the provider counted.
    undercounted: usize,
    turns: usize,
}

struct Adversary {
    window: u64,
    limits: ResolvedLimits,
    /// Whether it says how many tokens a request had.
    reports_usage: bool,
    /// Bytes of each tool result and what it is made of, in the order the calls are made.
    script: Vec<(usize, &'static str)>,
    log: Arc<Mutex<Log>>,
}

impl Adversary {
    fn count(&self, history: &[ChatMessage], tools: &[Value]) -> u64 {
        let framing = u64::from(self.limits.framing_tokens_per_message.unwrap_or(32));
        let image = self
            .limits
            .max_tokens_per_image
            .map_or(UNDOCUMENTED_IMAGE_TOKENS, u64::from);
        let messages: u64 = history
            .iter()
            .map(|message| {
                let calls = message.tool_calls.iter().flatten();
                let images = message
                    .content
                    .iter()
                    .filter(|part| matches!(part, MessagePart::Image { .. }))
                    .count() as u64;
                framing
                    + images * image
                    + text_tokens(&message.text())
                    + calls
                        .map(|call| text_tokens(&call.arguments.to_string()))
                        .sum::<u64>()
            })
            .sum();
        messages
            + tools
                .iter()
                .map(|t| t.to_string().len() as u64)
                .sum::<u64>()
    }
}

#[async_trait]
impl ModelBackend for Adversary {
    async fn generate(&self, _: &[ChatMessage]) -> Result<ModelResponse, String> {
        Err("the loop calls `call`".into())
    }
    fn resolved_limits(&self) -> ResolvedLimits {
        self.limits.clone()
    }
    async fn call(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
        _schema: Option<&Value>,
        options: &ModelCallOptions,
        _on_event: &mut (dyn FnMut(ModelEvent) + Send),
    ) -> Result<ModelReply, ModelError> {
        let summary = options.kind == CallKind::Summary;
        let window = options.context_window.or(self.limits.context_window);
        // The reply limit exactly as the model layer plans it.
        let planned = if summary {
            summary_reply_limit(options.summary_text_tokens, 0, window, options.prompt)
        } else {
            plan_reply_limit(LimitInputs {
                reply_limit: options.reply_limit.or(self.limits.reply_limit),
                window,
                prompt: options.prompt,
                first_request: options.first_request,
                requires_limit: self.limits.requires_reply_limit,
            })
        };
        let granted = match planned {
            ReplyLimit::Send(limit) => u64::from(limit.unwrap_or(1)),
            ReplyLimit::RoomTooSmall { room, needed } => {
                return Err(ModelError::RoomTooSmall { room, needed })
            }
        };
        let prompt = self.count(history, tools);
        let mut log = self.log.lock();
        log.requests.push((prompt + granted, summary));
        log.prompts
            .push((prompt, options.prompt.map_or(0, |counted| counted.tokens)));
        if options
            .prompt
            .is_some_and(|counted| counted.tokens < prompt)
        {
            log.undercounted += 1;
        }
        if prompt + granted > self.window {
            log.refused += 1;
            return Err(ModelError::ContextOverflow(format!(
                "{prompt} + {granted} tokens are over {}",
                self.window
            )));
        }
        let mut tool_calls = Vec::new();
        let content = if summary {
            Some(DENSE.to_string().repeat((granted / 2) as usize))
        } else if let Some((bytes, fill)) = self.script.get(log.turns) {
            tool_calls.push(ToolCall {
                id: format!("c{}", log.turns),
                name: "fetch".into(),
                arguments: json!({"bytes": bytes, "fill": fill, "n": log.turns}),
            });
            log.turns += 1;
            None
        } else {
            Some("done".into())
        };
        Ok(ModelReply::from_response(ModelResponse {
            content,
            tool_calls,
            prompt_tokens: if self.reports_usage { prompt } else { 0 },
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens: u64::from(self.reports_usage),
            reasoning_tokens: 0,
            total_tokens: if self.reports_usage { prompt + 1 } else { 0 },
            latency_ms: 0.0,
            provider: None,
            model: None,
            estimated_cost_usd: None,
            cost_rate_provenance: None,
        }))
    }
}

struct Fetch;

#[async_trait]
impl ToolBackend for Fetch {
    fn name(&self) -> &str {
        "fetch"
    }
    fn description(&self) -> &str {
        "returns text"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {
            "bytes": {"type": "integer"}, "fill": {"type": "string"}, "n": {"type": "integer"}
        }}))
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let fill = arguments["fill"].as_str().unwrap_or("a");
        let bytes = arguments["bytes"].as_u64().unwrap_or(0) as usize;
        Ok(fill.repeat(bytes / fill.len().max(1)))
    }
}

/// A run whose results alternate between cheap and dense text, with two results of a third of the
/// window: several windows' worth in all. `histories`: whether to run without a caller's history,
/// with one, or both.
async fn run(
    name: &str,
    window: u64,
    limits: ResolvedLimits,
    config: RunnerConfig,
    histories: &[bool],
) {
    let part = window as usize / 8;
    let script: Vec<(usize, &'static str)> = (0..24)
        .map(|n| match n {
            9 | 17 => (window as usize / 3, "#"),
            n if n % 3 == 0 => (part, "#"),
            _ => (part, "a"),
        })
        .collect();
    for &with_history in histories {
        let history = with_history.then(|| {
            vec![
                ChatMessage::user("a".repeat(part)),
                ChatMessage::with_parts("assistant", vec![MessagePart::text("#".repeat(part))]),
            ]
        });
        run_script(
            name,
            window,
            limits.clone(),
            config.clone(),
            script.clone(),
            history,
        )
        .await;
    }
}

/// A run over `script` after `history`: it compacts, and no request is over the window or counted
/// lower than the provider counts it.
async fn run_script(
    name: &str,
    window: u64,
    limits: ResolvedLimits,
    config: RunnerConfig,
    script: Vec<(usize, &'static str)>,
    history: Option<Vec<ChatMessage>>,
) {
    let known = limits
        .context_window
        .or(config.context_window_tokens.map(|w| w as u64));
    let turns = script.len();
    let log = Arc::new(Mutex::new(Log::default()));
    let trace = format!("trace-{}", history.is_some());
    let model = Adversary {
        window,
        limits,
        reports_usage: true,
        script,
        log: log.clone(),
    };
    let runner = CoreRunner::with_config(
        Arc::new(model),
        vec![Arc::new(Fetch)],
        turns + 2,
        ArtifactBarrierConfig::default(),
        config,
    );
    let mut compactions = 0;
    let result = {
        let mut on_event = |event: ish_data_plane::types::StreamEvent| {
            compactions += usize::from(event.event_type == "compaction");
        };
        runner
            .run_with_history_streaming(
                trace,
                Some("system".into()),
                "the task".into(),
                history,
                &mut on_event,
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"))
    };
    assert_eq!(result.content, "done", "{name}");
    assert_eq!(result.stop_reason, StopReason::EndTurn, "{name}");
    assert!(compactions >= 1, "{name}: the run outgrows its window");
    let log = log.lock();
    assert_eq!(log.turns, turns, "{name}");
    if known.is_some() {
        assert_eq!(log.refused, 0, "{name}: no request is over the window");
        assert_eq!(log.undercounted, 0, "{name}: every count is an upper bound");
    }
    assert!(
        log.requests.iter().any(|(_, summary)| *summary),
        "{name}: summaries are held to the limit too"
    );
}

/// Images, CJK text and emoji, in the caller's history and in the tool results: each is counted no
/// lower than the provider counts it, at a documented cost per image and at an undocumented one.
#[tokio::test]
async fn images_cjk_and_emoji_are_counted_no_lower_than_the_provider_counts() {
    const WINDOW: u64 = 131_072;
    let part = WINDOW as usize / 8;
    let script: Vec<(usize, &'static str)> = (0..24)
        .map(|n| (part, ["\u{6f22}", "\u{1f600}", "a"][n % 3]))
        .collect();
    let history = vec![
        ChatMessage::with_parts(
            "user",
            std::iter::once(MessagePart::text("\u{6f22}".repeat(part / 6)))
                .chain((0..8).map(|_| MessagePart::image("image/png", TINY_PNG)))
                .collect(),
        ),
        ChatMessage::with_parts(
            "assistant",
            vec![MessagePart::text("\u{1f600}".repeat(part / 8))],
        ),
    ];
    for model in ["claude-opus-4-7", "claude-haiku-4-5", "gpt-5"] {
        let entry = lookup(model).expect("a model of the table");
        let limits = ResolvedLimits {
            context_window: Some(WINDOW),
            reply_limit: Some(8_192),
            requires_reply_limit: entry.provider == "anthropic",
            framing_tokens_per_message: entry.framing_tokens_per_message,
            max_tokens_per_image: entry.images.and_then(|images| images.max_tokens_per_image),
            image_limits: entry.images,
            images: true,
            ..ResolvedLimits::default()
        };
        run_script(
            model,
            WINDOW,
            limits,
            RunnerConfig::default(),
            script.clone(),
            Some(history.clone()),
        )
        .await;
    }
}

/// A run of `turns` calls whose results are `bytes` of ordinary text, four bytes a token.
async fn ordinary_run(window: usize, reply_limit: usize, turns: usize, bytes: usize) -> Log {
    run_of_text(window, reply_limit, turns, bytes, true).await.0
}

/// The same, with the codes of the warnings, from a provider that may leave out the usage.
async fn run_of_text(
    window: usize,
    reply_limit: usize,
    turns: usize,
    bytes: usize,
    reports_usage: bool,
) -> (Log, Vec<String>) {
    let log = Arc::new(Mutex::new(Log::default()));
    let model = Adversary {
        window: window as u64,
        limits: ResolvedLimits::default(),
        reports_usage,
        script: vec![(bytes, "a"); turns],
        log: log.clone(),
    };
    let config = RunnerConfig {
        context_window_tokens: Some(window),
        context_max_output_tokens: Some(reply_limit),
        ..RunnerConfig::default()
    };
    let runner = CoreRunner::with_config(
        Arc::new(model),
        vec![Arc::new(Fetch)],
        turns + 2,
        ArtifactBarrierConfig::default(),
        config,
    );
    let mut warnings = Vec::new();
    let mut on_event = |event: ish_data_plane::types::StreamEvent| {
        if event.event_type == "warning" {
            warnings.push(event.data["code"].as_str().unwrap_or_default().to_string());
        }
    };
    let result = runner
        .run_with_history_streaming(
            "ordinary".into(),
            Some("system".into()),
            "the task".into(),
            None,
            &mut on_event,
        )
        .await
        .unwrap();
    assert_eq!(result.content, "done");
    let log = std::mem::take(&mut *log.lock());
    assert_eq!((log.turns, log.refused, log.undercounted), (turns, 0, 0));
    (log, warnings)
}

/// A provider that never says what a request used: every request is counted whole, at a token a byte, so none is over the
/// window; compaction still runs, and the run says once that the counts are ish's own.
#[tokio::test]
async fn a_run_whose_provider_reports_no_usage_stays_in_the_window_and_says_so_once() {
    let (log, warnings) = run_of_text(32_768, 1_024, 30, 4_000, false).await;
    let summaries = log.requests.iter().filter(|(_, summary)| *summary);
    assert!(summaries.count() >= 1);
    let missing = warnings.iter().filter(|code| *code == "usage_missing");
    assert_eq!(missing.count(), 1, "{warnings:?}");
}

/// A system prompt with its instructions and a task of 30 KB together, a quarter of a 32k window:
/// every request holds them whole, the first one is granted the full reply limit, and the run
/// compacts what comes after them and ends.
#[tokio::test]
async fn a_run_with_a_mandatory_part_of_30_kb_compacts_and_ends() {
    const PART: usize = 10 * 1024;
    const MANDATORY: u64 = 3 * PART as u64 / 4; // in tokens, four bytes each
    let log = Arc::new(Mutex::new(Log::default()));
    let model = Adversary {
        window: 32_768,
        limits: ResolvedLimits::default(),
        reports_usage: true,
        script: vec![(4_000, "a"); 30],
        log: log.clone(),
    };
    let config = RunnerConfig {
        context_window_tokens: Some(32_768),
        context_max_output_tokens: Some(8_192),
        ..RunnerConfig::default()
    };
    let runner = CoreRunner::with_config(
        Arc::new(model),
        vec![Arc::new(Fetch)],
        32,
        ArtifactBarrierConfig::default(),
        config,
    );
    let system = format!("{}\n{}", "s".repeat(PART), "i".repeat(PART));
    let mut compactions = 0;
    let result = {
        let mut on_event = |event: ish_data_plane::types::StreamEvent| {
            compactions += usize::from(event.event_type == "compaction");
        };
        runner
            .run_with_history_streaming(
                "mandatory".into(),
                Some(system),
                "t".repeat(PART),
                None,
                &mut on_event,
            )
            .await
            .unwrap()
    };
    assert_eq!(result.content, "done");
    assert_eq!(result.stop_reason, StopReason::EndTurn);
    assert!(
        compactions >= 1,
        "30 results outgrow what the window has left"
    );
    let log = log.lock();
    assert_eq!((log.turns, log.refused, log.undercounted), (30, 0, 0));
    let (first, _) = log.prompts[0];
    assert_eq!(log.requests[0].0 - first, 8_192, "the reply limit granted");
    for (prompt, _) in &log.prompts {
        assert!(*prompt >= MANDATORY, "{prompt}: the mandatory part is cut");
    }
}

/// Text the provider has not counted yet is taken at a token a byte. Ordinary text has four bytes a
/// token, so compaction comes early: by the part of the text added since the last report that was
/// counted too high, and by no more.
#[tokio::test]
async fn compaction_of_ordinary_text_is_early_by_no_more_than_the_new_text_is_overcounted() {
    const TRIGGER: u64 = 27_648; // of a 32k window with a reply limit of 1,024
    const RESULT: u64 = 4_000;
    // The call, the message frames and the reply the provider reported.
    const AROUND: u64 = 300;
    let log = ordinary_run(32_768, 1_024, 30, RESULT as usize).await;
    let first = log.requests.iter().position(|(_, summary)| *summary);
    let first = first.expect("30 results of 1,000 tokens outgrow a 32k window");
    let (reported, counted) = log.prompts[first - 1];
    assert!(
        counted < TRIGGER,
        "{counted}: compaction was due a request before"
    );
    // The request that was not sent, as the provider would have counted it.
    let unsent = reported + RESULT / 4;
    assert!(unsent < TRIGGER, "{unsent}: compaction came late");
    let early = TRIGGER - unsent;
    let overcounted = RESULT - RESULT / 4 + AROUND;
    assert!(
        early <= overcounted,
        "compaction fired {early} tokens before the trigger, the new text was overcounted by {overcounted}"
    );
}

/// The length of the conversation in messages is no reason to compact.
#[tokio::test]
async fn a_run_of_forty_messages_below_the_trigger_does_not_compact() {
    let log = ordinary_run(131_072, 4_096, 20, 400).await;
    assert_eq!(
        log.requests.len(),
        21,
        "20 calls, their results and the end"
    );
    assert!(log.requests.iter().all(|(_, summary)| !summary));
}

#[tokio::test]
async fn no_request_is_over_the_window_of_any_model_in_the_table() {
    for entry in TABLE {
        let limits = ResolvedLimits {
            context_window: entry.context_window,
            reply_limit: entry.reply_limit,
            requires_reply_limit: entry.provider == "anthropic",
            framing_tokens_per_message: entry.framing_tokens_per_message,
            ..ResolvedLimits::default()
        };
        // A model whose window is not known has one all the same: overflow recovery finds it.
        let window = entry.context_window.unwrap_or(256_000);
        run(
            entry.model,
            window,
            limits,
            RunnerConfig::default(),
            &[true],
        )
        .await;
    }
}

#[tokio::test]
async fn no_request_is_over_a_262k_window_the_caller_set() {
    for reply_limit in [None, Some(4_096), Some(65_536)] {
        let config = RunnerConfig {
            context_window_tokens: Some(262_144),
            context_max_output_tokens: reply_limit,
            ..RunnerConfig::default()
        };
        run(
            "262k",
            262_144,
            ResolvedLimits::default(),
            config,
            &[false, true],
        )
        .await;
    }
}

//! What a session's conversation takes of the context window, and what the session has cost.
//!
//! Every number is one ish was told: a member it does not know is `None`, never an estimate.
//!
//! - **Used** is what the provider reported for the last reply of the session's own run: the
//!   prompt tokens (those read from a cache are part of them) and the completion tokens, which
//!   are part of the next prompt. Subagents, drafts and the summary calls of a compaction have a
//!   context of their own and do not count. After a compaction it is unknown until the next
//!   reply. The session stores it with the conversation it belongs to.
//! - **Window** is the model's limit as the run resolved it.
//! - **Cost** is that of every call the session was billed for: replies, failed attempts, summary
//!   calls, subagents at any depth, and background jobs that go on after the turn. One call
//!   without a known price makes the whole sum unknown; the part that is known stays readable.

use crate::config::RunnerConfig;
use crate::turn_loop::{within_run_usage, RunUsage, UsageTotals};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The known part of the session's cost, and whether that is all of it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    #[serde(rename = "usd")]
    pub known_usd: f64,
    pub complete: bool,
}

impl Default for Cost {
    fn default() -> Self {
        Self {
            known_usd: 0.0,
            complete: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Saved", into = "Saved")]
pub struct Meter {
    /// Tokens of the conversation.
    pub used: Option<u64>,
    /// Tokens the model's context window holds.
    pub window: Option<u64>,
    pub cost: Cost,
}

/// A meter as a session's state holds it.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    context: SavedContext,
    #[serde(default)]
    cost: Cost,
}

#[derive(Default, Serialize, Deserialize)]
struct SavedContext {
    used: Option<u64>,
    size: Option<u64>,
}

impl From<Saved> for Meter {
    fn from(saved: Saved) -> Self {
        Self {
            used: saved.context.used,
            window: saved.context.size,
            cost: saved.cost,
        }
    }
}

impl From<Meter> for Saved {
    fn from(meter: Meter) -> Self {
        Self {
            context: SavedContext {
                used: meter.used,
                size: meter.window,
            },
            cost: meter.cost,
        }
    }
}

impl Meter {
    /// The session's cost, when every call's price is known.
    pub fn cost_usd(&self) -> Option<f64> {
        (self.cost.complete && self.cost.known_usd.is_finite()).then_some(self.cost.known_usd)
    }
}

#[derive(Default)]
struct Context {
    used: Option<u64>,
    window: Option<u64>,
}

/// The meter of one session, kept over its turns. The runs of its turns report to it.
pub struct SessionMeter {
    context: Mutex<Context>,
    /// Never closed: a background job whose turn has ended still adds to it.
    spent: Arc<RunUsage>,
}

impl SessionMeter {
    /// `stored` is what [`Self::read`] gave, or the default for a new session.
    pub fn new(stored: Meter) -> Arc<Self> {
        let spent = RunUsage::detached_scope(None);
        spent.restore(UsageTotals {
            cost_usd: stored.cost.known_usd,
            cost_estimate_complete: stored.cost.complete,
            ..UsageTotals::default()
        });
        Arc::new(Self {
            context: Mutex::new(Context {
                used: stored.used,
                window: stored.window,
            }),
            spent,
        })
    }

    pub fn read(&self) -> Meter {
        let context = self.context.lock();
        Meter {
            used: context.used,
            window: context.window,
            cost: self.cost(),
        }
    }

    fn cost(&self) -> Cost {
        let (totals, _) = self.spent.totals_and_forwarded();
        Cost {
            known_usd: totals.cost_usd,
            complete: totals.cost_estimate_complete && !totals.guessed_price,
        }
    }

    /// Run `turn` (a run whose config has this meter) as a turn of the session. `usage_scope` is
    /// the one of its config: a turn that another run delegated counts there as well.
    pub async fn measure<F: std::future::Future>(
        &self,
        usage_scope: Option<&str>,
        turn: F,
    ) -> F::Output {
        within_run_usage(RunUsage::tallied(usage_scope, self.spent.clone()), turn).await
    }

    pub(crate) fn window_known(&self, window: Option<u64>) {
        self.context.lock().window = window.filter(|tokens| *tokens > 0);
    }

    pub(crate) fn replied(&self, prompt_tokens: u64, completion_tokens: u64) {
        self.context.lock().used =
            (prompt_tokens > 0).then(|| prompt_tokens.saturating_add(completion_tokens));
    }

    pub(crate) fn compacted(&self) {
        self.context.lock().used = None;
    }
}

/// Whether the run's per-token rates are rates somebody gave. The defaults of
/// [`RunnerConfig`] are a guess that lets a budget work, and two zeros say that nothing was set.
pub(crate) fn rates_known(config: &RunnerConfig) -> bool {
    let rates = |config: &RunnerConfig| {
        (
            config.prompt_cost_per_million_tokens,
            config.completion_cost_per_million_tokens,
        )
    };
    config.cost_rate_provenance.is_some()
        || (rates(config) != (0.0, 0.0) && rates(config) != rates(&RunnerConfig::default()))
}

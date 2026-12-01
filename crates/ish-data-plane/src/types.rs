use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Some(content.into()),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn tool(
        content: impl Into<String>,
        tool_call_id: impl Into<String>,
        name: Option<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content.into()),
            name,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    /// Prompt tokens served from a cache. Included in `prompt_tokens`.
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    /// Prompt tokens written into a cache. Included in `prompt_tokens`.
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub latency_ms: f64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate_provenance: Option<CostRateProvenance>,
}

/// Caller-supplied metadata describing the rate card used for an estimate.
/// This does not represent provider-billed cost; it makes the estimate's
/// source, revision, and freshness visible and enforceable for cost budgets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CostRateProvenance {
    pub source: String,
    pub revision: String,
    pub expires_at_unix: f64,
}

impl CostRateProvenance {
    pub fn validate(&self, now_unix: f64) -> Result<(), String> {
        if self.source.trim().is_empty() {
            return Err("cost_rate_provenance.source must be non-empty".into());
        }
        if self.revision.trim().is_empty() {
            return Err("cost_rate_provenance.revision must be non-empty".into());
        }
        if !self.expires_at_unix.is_finite() || self.expires_at_unix <= now_unix {
            return Err("cost_rate_provenance is expired or has invalid expiry".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelUsage {
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_prompt_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate_provenance: Option<CostRateProvenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    pub trace_id: String,
    pub content: String,
    pub history: Vec<ChatMessage>,
    pub tool_calls_count: usize,
    pub duration_ms: f64,
    pub total_tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    pub total_cost_usd: f64,
    /// Cost is currently computed from configured token rates; providers do not
    /// report billed currency amounts through the shared model interface yet.
    pub cost_is_estimate: bool,
    /// False when at least one turn reported usage that could not be priced.
    #[serde(default = "default_true")]
    pub cost_estimate_complete: bool,
    pub data: Option<serde_json::Value>,
    /// Per-turn estimates and their rate-card provenance.
    #[serde(default)]
    pub model_usages: Vec<ModelUsage>,
    /// Observable evidence for configured output and artifact checks.
    #[serde(default)]
    pub verification: VerificationReport,
}

pub fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VerificationReport {
    /// `passed`, `incomplete`, or `not_configured`.
    pub status: String,
    #[serde(default)]
    pub structured_output_configured: bool,
    #[serde(default)]
    pub structured_output_validated: bool,
    #[serde(default)]
    pub expected_artifacts: Vec<String>,
    #[serde(default)]
    pub missing_artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamEvent {
    pub event_type: String, // "token", "tool_call", "observation", "done"
    pub data: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

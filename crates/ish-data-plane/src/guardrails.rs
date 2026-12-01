use crate::permissions::fnmatch_simple;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

pub fn sanitize_data_plane(
    payload: &str,
    mask_secrets: bool,
    mask_pii: bool,
    custom_patterns: &[(String, String)],
) -> String {
    if payload.is_empty() {
        return String::new();
    }
    let mut san = payload.to_string();
    if mask_secrets {
        static SECRET_SANITIZE_RE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
        let secret_rules = SECRET_SANITIZE_RE.get_or_init(|| {
            [
                (
                    r"(?i)(bearer\s+)[a-zA-Z0-9_\-\.]{16,}",
                    "${1}[REDACTED_TOKEN]",
                ),
                (
                    r#"(?i)(api[_-]?key\s*[:=]\s*['"]?)[a-zA-Z0-9_\-]{16,}['"]?"#,
                    "${1}[REDACTED_API_KEY]",
                ),
                (
                    r#"(?i)(password\s*[:=]\s*['"]?)[^\s'"]{6,}['"]?"#,
                    "${1}[REDACTED_PASSWORD]",
                ),
                (r"sk-[a-zA-Z0-9]{20,}", "[REDACTED_KEY]"),
                (r"AKIA[0-9A-Z]{16}", "[REDACTED_AWS_KEY]"),
            ]
            .into_iter()
            .filter_map(|(p, r)| Regex::new(p).ok().map(|re| (re, r)))
            .collect()
        });
        for (re, repl) in secret_rules {
            san = re.replace_all(&san, *repl).into_owned();
        }
    }
    if mask_pii {
        static PII_SANITIZE_RE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
        let pii_rules = PII_SANITIZE_RE.get_or_init(|| {
            [
                (
                    r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b",
                    "[REDACTED_EMAIL]",
                ),
                (r"\b\d{3}-\d{2}-\d{4}\b", "[REDACTED_SSN]"),
                (
                    r"\b(?:\+?1[-. ]?)?\(?\d{3}\)?[-. ]?\d{3}[-. ]?\d{4}\b",
                    "[REDACTED_PHONE]",
                ),
            ]
            .into_iter()
            .filter_map(|(p, r)| Regex::new(p).ok().map(|re| (re, r)))
            .collect()
        });
        for (re, repl) in pii_rules {
            san = re.replace_all(&san, *repl).into_owned();
        }
    }
    for (pat, repl) in custom_patterns {
        if let Ok(re) = Regex::new(pat) {
            san = re.replace_all(&san, repl.as_str()).to_string();
        }
    }
    san
}

pub fn check_network_domain(
    host_or_url: &str,
    allowed_domains: &[String],
    default_allow: bool,
) -> bool {
    if allowed_domains.is_empty() {
        return default_allow;
    }
    let stripped = host_or_url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host_port = stripped.split('/').next().unwrap_or(stripped);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .to_lowercase();
    allowed_domains.iter().any(|p| {
        let pl = p.to_lowercase();
        fnmatch_simple(&host, &pl) || (pl.starts_with("*.") && host == pl[2..])
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RegisterAccessRule {
    pub agent_pattern: String,
    pub source_tool_pattern: String,
    #[serde(default)]
    pub target_tool_pattern: Option<String>,
    pub mode: String, // "allow" or "deny"
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NativeDataPlanePolicy {
    pub rules: Vec<RegisterAccessRule>,
    pub default_mode: String, // "allow" or "deny"
    #[serde(default)]
    pub mask_secrets: bool,
    #[serde(default)]
    pub mask_pii: bool,
    #[serde(default)]
    pub custom_patterns: Vec<(String, String)>,
}

pub type DataPlanePolicy = NativeDataPlanePolicy;

/// Action being performed by a host-provided data-plane policy callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyCallbackAction {
    Authorize,
    Sanitize,
}

/// Normalized result returned by a host-provided data-plane policy callback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyCallbackDecision {
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sanitized_payload: Option<String>,
}

/// Validate callback results consistently for every language binding.
///
/// A callback may return a boolean or an object with a boolean `allowed`
/// field. Sanitization callbacks may additionally return a string-valued
/// `sanitized_payload`; `null` means the native sanitizer should be used.
pub fn normalize_policy_callback_result(
    action: PolicyCallbackAction,
    result: &Value,
) -> Result<PolicyCallbackDecision, String> {
    if let Some(allowed) = result.as_bool() {
        return Ok(PolicyCallbackDecision {
            allowed,
            reason: (!allowed && action == PolicyCallbackAction::Sanitize)
                .then(|| "Custom policy denied sanitization".to_string()),
            sanitized_payload: None,
        });
    }

    let object = result.as_object().ok_or_else(|| match action {
        PolicyCallbackAction::Authorize => {
            "Custom policy callback must return bool or an object with boolean 'allowed'"
                .to_string()
        }
        PolicyCallbackAction::Sanitize => {
            "Custom sanitization callback must return bool or PolicyDecision".to_string()
        }
    })?;
    let allowed = object
        .get("allowed")
        .and_then(Value::as_bool)
        .ok_or_else(|| match action {
            PolicyCallbackAction::Authorize => {
                "Custom policy callback returned an invalid decision".to_string()
            }
            PolicyCallbackAction::Sanitize => {
                "Custom sanitization callback returned an invalid decision".to_string()
            }
        })?;
    let reason = object
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sanitized_payload = match object.get("sanitized_payload") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return Err("Custom sanitization callback returned a non-string payload".to_string())
        }
    };
    Ok(PolicyCallbackDecision {
        allowed,
        reason: if !allowed && action == PolicyCallbackAction::Sanitize {
            Some(
                reason
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "Custom policy denied sanitization".to_string()),
            )
        } else {
            reason
        },
        sanitized_payload,
    })
}

/// Host-provided policy engine invoked by the Rust runner for decisions whose
/// implementation belongs to the embedding application (OPA, Cedar, etc.).
/// The runner owns when the check happens and fails closed on callback errors.
pub trait DataPlaneAccessControl: Send + Sync {
    fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String>;

    /// Optionally return a host-policy replacement for a resolved payload.
    /// `None` preserves the configured native sanitizer behavior.
    fn sanitize_payload(
        &self,
        _calling_agent: &str,
        _source_tool: &str,
        _target_tool: &str,
        _payload: &str,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Sanitize a string supplied directly in a tool argument. The empty
    /// source name distinguishes it from content dereferenced from a handle.
    fn sanitize_literal_payload(
        &self,
        calling_agent: &str,
        target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        self.sanitize_payload(calling_agent, "", target_tool, payload)
    }
}

/// Asynchronous host policy contract for runners whose policy decision is
/// provided by an async host callback. Existing synchronous embedders keep
/// using [`DataPlaneAccessControl`]; the Rust runner selects this contract
/// when configured and awaits it at the data-resolution boundary.
#[async_trait::async_trait]
pub trait AsyncDataPlaneAccessControl: Send + Sync {
    async fn check_access(
        &self,
        calling_agent: &str,
        source_tool: &str,
        target_tool: &str,
        payload_length: usize,
    ) -> Result<bool, String>;

    async fn sanitize_payload(
        &self,
        _calling_agent: &str,
        _source_tool: &str,
        _target_tool: &str,
        _payload: &str,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Async counterpart for sanitizing a literal string tool argument.
    async fn sanitize_literal_payload(
        &self,
        calling_agent: &str,
        target_tool: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        self.sanitize_payload(calling_agent, "", target_tool, payload)
            .await
    }
}

impl NativeDataPlanePolicy {
    pub fn new(rules: Vec<RegisterAccessRule>, default_mode: &str) -> Self {
        Self {
            rules,
            default_mode: default_mode.to_string(),
            mask_secrets: false,
            mask_pii: false,
            custom_patterns: Vec::new(),
        }
    }

    pub fn with_sanitization(
        rules: Vec<RegisterAccessRule>,
        default_mode: &str,
        mask_secrets: bool,
        mask_pii: bool,
        custom_patterns: Vec<(String, String)>,
    ) -> Self {
        Self {
            rules,
            default_mode: default_mode.to_string(),
            mask_secrets,
            mask_pii,
            custom_patterns,
        }
    }

    pub fn sanitize(&self, payload: &str) -> String {
        sanitize_data_plane(
            payload,
            self.mask_secrets,
            self.mask_pii,
            &self.custom_patterns,
        )
    }

    pub fn check_access_with_target(
        &self,
        calling_agent: &str,
        target_tool: &str,
        source_tool: &str,
    ) -> bool {
        if target_tool.is_empty() {
            return false;
        }
        let matching_rules: Vec<&RegisterAccessRule> = self
            .rules
            .iter()
            .filter(|r| {
                fnmatch_simple(calling_agent, &r.agent_pattern)
                    && fnmatch_simple(source_tool, &r.source_tool_pattern)
                    && r.target_tool_pattern
                        .as_ref()
                        .is_none_or(|tp| fnmatch_simple(target_tool, tp))
            })
            .collect();

        if !matching_rules.is_empty() {
            // Explicit deny overrides allow
            if matching_rules.iter().any(|r| r.mode == "deny") {
                return false;
            }
            matching_rules.iter().any(|r| r.mode == "allow")
        } else {
            self.default_mode == "allow"
        }
    }

    pub fn check_access(&self, calling_agent: &str, source_tool: &str) -> bool {
        self.check_access_with_target(calling_agent, "*", source_tool)
    }
}

#[cfg(test)]
mod policy_callback_tests {
    use super::{normalize_policy_callback_result, PolicyCallbackAction, PolicyCallbackDecision};
    use serde_json::json;

    #[test]
    fn authorization_accepts_boolean_and_typed_decision() {
        assert_eq!(
            normalize_policy_callback_result(PolicyCallbackAction::Authorize, &json!(true))
                .unwrap(),
            PolicyCallbackDecision {
                allowed: true,
                reason: None,
                sanitized_payload: None,
            }
        );
        assert_eq!(
            normalize_policy_callback_result(
                PolicyCallbackAction::Authorize,
                &json!({"allowed": false, "reason": "blocked"})
            )
            .unwrap(),
            PolicyCallbackDecision {
                allowed: false,
                reason: Some("blocked".into()),
                sanitized_payload: None,
            }
        );
    }

    #[test]
    fn sanitizer_supports_custom_text_or_native_fallback() {
        let custom = normalize_policy_callback_result(
            PolicyCallbackAction::Sanitize,
            &json!({"allowed": true, "sanitized_payload": "redacted"}),
        )
        .unwrap();
        assert_eq!(custom.sanitized_payload.as_deref(), Some("redacted"));

        let fallback = normalize_policy_callback_result(
            PolicyCallbackAction::Sanitize,
            &json!({"allowed": true, "sanitized_payload": null}),
        )
        .unwrap();
        assert_eq!(fallback.sanitized_payload, None);
    }

    #[test]
    fn invalid_callback_result_shapes_fail_closed_with_stable_errors() {
        assert_eq!(
            normalize_policy_callback_result(PolicyCallbackAction::Authorize, &json!("deny"))
                .unwrap_err(),
            "Custom policy callback must return bool or an object with boolean 'allowed'"
        );
        assert_eq!(
            normalize_policy_callback_result(
                PolicyCallbackAction::Sanitize,
                &json!({"allowed": true, "sanitized_payload": 42})
            )
            .unwrap_err(),
            "Custom sanitization callback returned a non-string payload"
        );
    }
}

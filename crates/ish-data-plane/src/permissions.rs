use serde::{Deserialize, Serialize};

pub fn fnmatch_simple(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Clone, Debug)]
pub struct PermissionRule {
    pub paths: Vec<String>,
    pub operations: Vec<String>,
    pub mode: String,
}

#[derive(Clone, Default)]
pub struct PermissionsManager {
    pub rules: Vec<PermissionRule>,
    pub default_mode: String,
}

/// Explainable result for a filesystem permission check.
/// `matched_rule_index` is zero-based and refers to the original rule list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecision {
    pub allowed: bool,
    pub operation: String,
    pub target_path: String,
    pub source: String,
    pub matched_rule_index: Option<usize>,
    pub matched_pattern: Option<String>,
    pub reason: String,
}

/// Map built-in filesystem tool names to the permission operation they
/// perform. Keeping this table in Rust gives every binding the same policy
/// vocabulary; tools without a built-in classification remain host-defined.
pub fn file_tool_operation(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "read_file" | "ls" | "glob" | "grep" => Some("read"),
        "write_file" | "edit_file" | "delete" => Some("write"),
        "execute" => Some("execute"),
        _ => None,
    }
}

impl PermissionsManager {
    pub fn new(rules: Vec<PermissionRule>, default_mode: &str) -> Self {
        Self {
            rules,
            default_mode: default_mode.to_string(),
        }
    }

    pub fn check(&self, operation: &str, target_path: &str) -> bool {
        self.explain(operation, target_path).allowed
    }

    /// Evaluate a request using the same first-match behavior as `check`,
    /// while returning the rule that determined the outcome.
    pub fn explain(&self, operation: &str, target_path: &str) -> PermissionDecision {
        let norm = normalize_permission_path(target_path);
        if norm == ".." || norm.starts_with("../") {
            return PermissionDecision {
                allowed: false,
                operation: operation.to_string(),
                target_path: target_path.to_string(),
                source: "traversal".to_string(),
                matched_rule_index: None,
                matched_pattern: None,
                reason: "denied because the path escapes its root via '..'".to_string(),
            };
        }
        let op_low = operation.to_lowercase();
        for (rule_index, rule) in self.rules.iter().enumerate() {
            if !rule
                .operations
                .iter()
                .any(|o| o == "*" || o.to_lowercase() == op_low)
            {
                continue;
            }
            for pattern in &rule.paths {
                let trimmed = pattern.trim_start_matches("./");
                let (neg, cp) = if let Some(stripped) = trimmed.strip_prefix('!') {
                    (true, stripped)
                } else {
                    (false, trimmed)
                };
                let prefix = cp.trim_end_matches('*');
                if fnmatch_simple(&norm, cp)
                    || fnmatch_simple(&norm, &format!("{}/**", cp))
                    || (!prefix.is_empty() && norm.starts_with(prefix))
                    || cp == "*"
                    || cp == "**"
                {
                    let allowed = if neg {
                        rule.mode != "allow"
                    } else {
                        rule.mode == "allow"
                    };
                    return PermissionDecision {
                        allowed,
                        operation: operation.to_string(),
                        target_path: target_path.to_string(),
                        source: "rule".to_string(),
                        matched_rule_index: Some(rule_index),
                        matched_pattern: Some(pattern.clone()),
                        reason: format!(
                            "{} by rule {} matching '{}'",
                            if allowed { "allowed" } else { "denied" },
                            rule_index,
                            pattern
                        ),
                    };
                }
            }
        }
        let allowed = self.default_mode == "allow";
        PermissionDecision {
            allowed,
            operation: operation.to_string(),
            target_path: target_path.to_string(),
            source: "default".to_string(),
            matched_rule_index: None,
            matched_pattern: None,
            reason: format!(
                "{} by default mode '{}' (no rule matched)",
                if allowed { "allowed" } else { "denied" },
                self.default_mode
            ),
        }
    }

    pub fn check_file_tool(&self, tool_name: &str, target_path: &str) -> Option<bool> {
        file_tool_operation(tool_name).map(|operation| self.check(operation, target_path))
    }

    pub fn explain_file_tool(
        &self,
        tool_name: &str,
        target_path: &str,
    ) -> Option<PermissionDecision> {
        file_tool_operation(tool_name).map(|operation| self.explain(operation, target_path))
    }
}

/// Collapse lexical `.` and `..` segments before matching permission rules.
/// This intentionally does not touch the filesystem: policy evaluation must
/// treat aliases such as `public/../secret/file` as `secret/file`.
fn normalize_permission_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let absolute = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if !absolute => parts.push(".."),
            ".." => {}
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

pub use crate::data_plane::guardrails;
pub use crate::data_plane::guardrails::*;
pub use crate::data_plane::masking as secret_masker;
pub use crate::data_plane::masking::*;

#[cfg(test)]
mod file_tool_permission_tests {
    use super::{file_tool_operation, PermissionRule, PermissionsManager};

    #[test]
    fn file_tool_operation_mapping_and_policy_are_shared_in_rust() {
        assert_eq!(file_tool_operation("read_file"), Some("read"));
        assert_eq!(file_tool_operation("write_file"), Some("write"));
        assert_eq!(file_tool_operation("execute"), Some("execute"));
        assert_eq!(file_tool_operation("custom_tool"), None);

        let manager = PermissionsManager::new(
            vec![PermissionRule {
                paths: vec!["secret/**".into()],
                operations: vec!["read".into()],
                mode: "deny".into(),
            }],
            "allow",
        );
        assert_eq!(
            manager.check_file_tool("read_file", "secret/key"),
            Some(false)
        );
        assert_eq!(
            manager.check_file_tool("read_file", "public/key"),
            Some(true)
        );
        assert_eq!(manager.check_file_tool("custom_tool", "secret/key"), None);
    }

    #[test]
    fn permission_explanation_reports_first_matching_rule_or_default() {
        let manager = PermissionsManager::new(
            vec![
                PermissionRule {
                    paths: vec!["src/**".into()],
                    operations: vec!["write".into()],
                    mode: "deny".into(),
                },
                PermissionRule {
                    paths: vec!["src/private/**".into()],
                    operations: vec!["write".into()],
                    mode: "allow".into(),
                },
            ],
            "allow",
        );

        let denied = manager.explain("write", "src/private/config.toml");
        assert!(!denied.allowed);
        assert_eq!(denied.source, "rule");
        assert_eq!(denied.matched_rule_index, Some(0));
        assert_eq!(denied.matched_pattern.as_deref(), Some("src/**"));
        assert!(denied.reason.contains("denied by rule 0"));

        let defaulted = manager.explain("read", "docs/README.md");
        assert!(defaulted.allowed);
        assert_eq!(defaulted.source, "default");
        assert_eq!(defaulted.matched_rule_index, None);
        assert!(defaulted.reason.contains("no rule matched"));
    }

    #[test]
    fn permission_rules_match_paths_after_parent_segments_are_collapsed() {
        let manager = PermissionsManager::new(
            vec![PermissionRule {
                paths: vec!["secret/**".into()],
                operations: vec!["read".into()],
                mode: "deny".into(),
            }],
            "allow",
        );

        for path in ["public/../secret/file", "public\\..\\secret\\file"] {
            let decision = manager.explain("read", path);
            assert!(!decision.allowed, "path {path:?} escaped the deny rule");
            assert_eq!(decision.matched_pattern.as_deref(), Some("secret/**"));
        }
    }

    #[test]
    fn permission_policy_denies_paths_that_escape_above_the_root() {
        let manager = PermissionsManager::new(
            vec![PermissionRule {
                paths: vec!["secret/**".into()],
                operations: vec!["read".into()],
                mode: "deny".into(),
            }],
            "allow",
        );

        for path in ["../secret/file", "public/../../secret/file"] {
            let decision = manager.explain("read", path);
            assert!(!decision.allowed, "path {path:?} was allowed");
            assert_eq!(decision.source, "traversal");
            assert!(decision.reason.contains("escapes its root"));
        }
    }
}

#[cfg(test)]
mod secret_unmask_sanitization_tests {
    use super::{NativeDataPlanePolicy, SecretMasker};

    #[test]
    fn unmask_applies_pii_policy_to_restored_secret_values() {
        let masker = SecretMasker::default();
        let token = masker.register("alice@example.com");
        let policy =
            NativeDataPlanePolicy::with_sanitization(Vec::new(), "allow", false, true, Vec::new());

        let unmasked = masker.unmask_str_with_policy(&token, "agent", "consumer", Some(&policy));

        assert_eq!(unmasked, "[REDACTED_EMAIL]");
    }
}

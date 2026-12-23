use super::guardrails::NativeDataPlanePolicy;
use crate::permissions::fnmatch_simple;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::SystemTime;
use uuid::Uuid;

fn current_timestamp_secs() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SecretRef(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Principal(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CanonicalToolId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArgumentPath(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretValue(pub String);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SecretMetadata {
    pub token: String,
    pub session_id: String,
    pub tenant_id: String,
    pub source_tool: String,
    pub calling_principal: String,
    pub allowed_targets: Vec<String>,
    pub allowed_argument_paths: Vec<String>,
    pub created_at_secs: f64,
    pub ttl_secs: f64,
    pub revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecurityPolicyError {
    UnissuedToken(String),
    TenantSessionMismatch {
        expected_tenant: String,
        actual_tenant: String,
        expected_session: String,
        actual_session: String,
    },
    UnauthorizedPrincipal {
        principal: String,
        allowed: String,
    },
    UnauthorizedTargetTool {
        tool: String,
        source_tool: String,
    },
    UnauthorizedArgumentPath {
        path: String,
        allowed: Vec<String>,
    },
    TokenExpired {
        token: String,
        elapsed_secs: u64,
        ttl_secs: u64,
    },
    TokenRevoked(String),
    SchemaMissingSecretAnnotation {
        tool: String,
        path: String,
    },
    SanitizationOverride(String),
    General(String),
}

/// A secret capability resolution error with the exact argument location that
/// failed. The legacy resolver still returns `SecurityPolicyError`; native
/// runner paths use this context to avoid reparsing its display string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityPolicyFailure {
    pub error: Box<SecurityPolicyError>,
    pub argument_path: String,
    pub marker: Option<String>,
}

impl std::fmt::Display for SecurityPolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnissuedToken(t) => write!(
                f,
                "SecurityPolicyError: Forged or unissued secret reference '{}' rejected by anti-injection gate",
                t
            ),
            Self::TenantSessionMismatch {
                expected_tenant,
                actual_tenant,
                expected_session,
                actual_session,
            } => {
                write!(
                    f,
                    "SecurityPolicyError: Tenant/session mismatch: expected tenant '{}' session '{}', got tenant '{}' session '{}'",
                    expected_tenant, expected_session, actual_tenant, actual_session
                )
            }
            Self::UnauthorizedPrincipal { principal, allowed } => {
                write!(
                    f,
                    "SecurityPolicyError: Principal '{}' is not authorized (allowed: '{}')",
                    principal, allowed
                )
            }
            Self::UnauthorizedTargetTool { tool, source_tool } => {
                write!(
                    f,
                    "SecurityPolicyError: Target tool '{}' is unauthorized to receive secret from source '{}'",
                    tool, source_tool
                )
            }
            Self::UnauthorizedArgumentPath { path, allowed } => {
                write!(
                    f,
                    "SecurityPolicyError: Argument path '{}' is not permitted for secret delivery (allowed: {:?})",
                    path, allowed
                )
            }
            Self::TokenExpired {
                token,
                elapsed_secs,
                ttl_secs,
            } => {
                write!(
                    f,
                    "SecurityPolicyError: Token '{}' has expired ({}s elapsed, TTL: {}s)",
                    token, elapsed_secs, ttl_secs
                )
            }
            Self::TokenRevoked(t) => {
                write!(f, "SecurityPolicyError: Token '{}' has been revoked", t)
            }
            Self::SchemaMissingSecretAnnotation { tool, path } => {
                write!(
                    f,
                    "SecurityPolicyError: Tool '{}' parameter at '{}' lacks required 'x-ish-secret-input' annotation",
                    tool, path
                )
            }
            Self::SanitizationOverride(r) => write!(
                f,
                "SecurityPolicyError: Sanitization precedence enforced: secret replaced with '{}'",
                r
            ),
            Self::General(msg) => write!(f, "SecurityPolicyError: {}", msg),
        }
    }
}

impl std::error::Error for SecurityPolicyError {}

/// What looks like a secret without being registered: the pattern and the group that holds the
/// secret. Each has its open form in [`crate::redact`].
pub(crate) fn secret_patterns() -> &'static [(Regex, usize)] {
    static SECRET_MASK_RE: OnceLock<Vec<(Regex, usize)>> = OnceLock::new();
    SECRET_MASK_RE.get_or_init(|| {
        [
            (r"sk-[a-zA-Z0-9_-]{20,}", 0),
            (r"Bearer\s+[a-zA-Z0-9_\-\.]{20,}", 0),
            (r"ghp_[a-zA-Z0-9]{36}", 0),
            (r"AKIA[0-9A-Z]{16}", 0),
            (
                r#"(?i)(?:api[_-]?key|secret|password|token)\s*[:=]\s*['"]([^'"]{8,})['"]"#,
                1,
            ),
            // A private key: a whole block, or the beginning of one.
            (
                concat!(
                    r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----(?:",
                    r"(?:-{0,4}[^-])*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----",
                    r"|(?:\\[rn]|[A-Za-z0-9+/=\s])*[A-Za-z0-9+/=]{40}(?:\\[rn]|[A-Za-z0-9+/=\s])*)",
                ),
                0,
            ),
        ]
        .into_iter()
        .filter_map(|(p, g)| Regex::new(p).ok().map(|r| (r, g)))
        .collect()
    })
}

#[derive(Default)]
struct SecretMaskerInner {
    vault: HashMap<String, String>,
    reverse_vault: HashMap<String, String>,
    vault_provenance: HashMap<String, Vec<String>>,
    manifest: HashMap<String, SecretMetadata>,
}

#[derive(Clone)]
pub struct SecretMasker {
    pub session_id: String,
    pub tenant_id: String,
    pub default_ttl_secs: f64,
    inner: Arc<RwLock<SecretMaskerInner>>,
}

impl Default for SecretMasker {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl SecretMasker {
    pub fn new(known_secrets: Vec<String>) -> Self {
        Self::with_session(
            known_secrets,
            &Uuid::new_v4().simple().to_string(),
            "default_tenant",
            3600.0,
        )
    }

    pub fn with_session(
        known_secrets: Vec<String>,
        session_id: &str,
        tenant_id: &str,
        default_ttl_secs: f64,
    ) -> Self {
        let masker = Self {
            session_id: session_id.to_string(),
            tenant_id: tenant_id.to_string(),
            default_ttl_secs,
            inner: Arc::new(RwLock::new(SecretMaskerInner::default())),
        };
        for s in known_secrets {
            if s.len() >= 6 {
                masker.register_with_provenance(&s, "system");
            }
        }
        masker
    }

    pub fn has_token(&self, token: &str) -> bool {
        self.inner.read().manifest.contains_key(token)
    }

    pub fn is_valid_token(&self, token: &str) -> bool {
        if let Some(meta) = self.inner.read().manifest.get(token) {
            if meta.revoked {
                return false;
            }
            let elapsed = current_timestamp_secs() - meta.created_at_secs;
            elapsed <= meta.ttl_secs
        } else {
            false
        }
    }

    pub fn revoke_token(&self, token: &str) -> bool {
        let mut inner = self.inner.write();
        if let Some(meta) = inner.manifest.get_mut(token) {
            meta.revoked = true;
            if let Some(sec) = inner.vault.get(token).cloned() {
                inner.reverse_vault.remove(&sec);
            }
            true
        } else {
            false
        }
    }

    pub fn register(&self, secret: &str) -> String {
        self.register_with_provenance(secret, "system")
    }

    pub fn register_with_provenance(&self, secret: &str, provenance: &str) -> String {
        self.register_capability(
            secret,
            provenance,
            "*",
            vec!["*".to_string()],
            vec!["*".to_string()],
            None,
        )
    }

    pub fn register_capability(
        &self,
        secret: &str,
        provenance: &str,
        calling_principal: &str,
        allowed_targets: Vec<String>,
        allowed_argument_paths: Vec<String>,
        ttl_secs: Option<f64>,
    ) -> String {
        let prov = if provenance.is_empty() {
            "unknown"
        } else {
            provenance
        };
        let mut inner = self.inner.write();
        if let Some(existing) = inner.reverse_vault.get(secret).cloned() {
            if prov != "unknown" {
                let entry = inner.vault_provenance.entry(existing.clone()).or_default();
                if entry.is_empty() || (entry.len() == 1 && entry[0] == "system") {
                    *entry = vec![prov.to_string()];
                } else if !entry.contains(&prov.to_string()) {
                    entry.push(prov.to_string());
                }
            }
            if let Some(meta) = inner.manifest.get_mut(&existing) {
                if !allowed_targets.is_empty() && allowed_targets != vec!["*".to_string()] {
                    meta.allowed_targets = allowed_targets;
                }
                if !allowed_argument_paths.is_empty()
                    && allowed_argument_paths != vec!["*".to_string()]
                {
                    meta.allowed_argument_paths = allowed_argument_paths;
                }
            }
            return existing;
        }

        let hex6 = &Uuid::new_v4().simple().to_string()[..6];
        let tok = format!("[SECRET:{}]", hex6);
        inner.vault.insert(tok.clone(), secret.to_string());
        inner.reverse_vault.insert(secret.to_string(), tok.clone());
        inner
            .vault_provenance
            .insert(tok.clone(), vec![prov.to_string()]);

        let meta = SecretMetadata {
            token: tok.clone(),
            session_id: self.session_id.clone(),
            tenant_id: self.tenant_id.clone(),
            source_tool: prov.to_string(),
            calling_principal: calling_principal.to_string(),
            allowed_targets,
            allowed_argument_paths,
            created_at_secs: current_timestamp_secs(),
            ttl_secs: ttl_secs.unwrap_or(self.default_ttl_secs),
            revoked: false,
        };
        inner.manifest.insert(tok.clone(), meta);

        tok
    }

    /// `value` with every secret this masker knows written as its token again: what a call whose
    /// tokens were resolved may show of its arguments.
    pub fn with_tokens(&self, value: &serde_json::Value) -> serde_json::Value {
        let mut known: Vec<(String, String)> = {
            let inner = self.inner.read();
            let vault = inner.reverse_vault.iter();
            vault.map(|(s, t)| (s.clone(), t.clone())).collect()
        };
        known.retain(|(secret, _)| !secret.is_empty());
        known.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        fn write(value: &serde_json::Value, known: &[(String, String)]) -> serde_json::Value {
            match value {
                serde_json::Value::String(text) => serde_json::Value::String(
                    known.iter().fold(text.clone(), |text, (secret, token)| {
                        text.replace(secret, token)
                    }),
                ),
                serde_json::Value::Array(items) => {
                    items.iter().map(|item| write(item, known)).collect()
                }
                serde_json::Value::Object(members) => members
                    .iter()
                    .map(|(name, member)| (name.clone(), write(member, known)))
                    .collect(),
                other => other.clone(),
            }
        }
        write(value, &known)
    }

    /// The registered secrets, in the order [`Self::mask`] replaces them (longest first).
    pub fn known_secrets(&self) -> Vec<String> {
        let mut known: Vec<String> = self.inner.read().reverse_vault.keys().cloned().collect();
        known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        known
    }

    pub fn mask(&self, text: &str) -> String {
        self.mask_with_provenance(text, "unknown")
    }

    pub fn mask_with_provenance(&self, text: &str, provenance: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let prov = if provenance.is_empty() {
            "unknown"
        } else {
            provenance
        };
        let mut res = text.to_string();
        let mut known: Vec<(String, String)> = self
            .inner
            .read()
            .reverse_vault
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        known.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        for (secret, tok) in known {
            if res.contains(&secret) {
                if prov != "unknown" {
                    let mut inner = self.inner.write();
                    let entry = inner.vault_provenance.entry(tok.clone()).or_default();
                    if entry.is_empty() || (entry.len() == 1 && entry[0] == "system") {
                        *entry = vec![prov.to_string()];
                    } else if !entry.contains(&prov.to_string()) {
                        entry.push(prov.to_string());
                    }
                }
                res = res.replace(&secret, &tok);
            }
        }

        let compiled = secret_patterns();
        for (re, group_idx) in compiled {
            let matches: Vec<String> = re
                .captures_iter(&res)
                .filter_map(|cap| cap.get(*group_idx).map(|m| m.as_str().to_string()))
                .collect();
            for val in matches {
                let existing_tok = self.inner.read().reverse_vault.get(&val).cloned();
                if !val.starts_with("[SECRET:") && existing_tok.is_none() {
                    let tok = self.register_with_provenance(&val, prov);
                    res = res.replace(&val, &tok);
                } else if let Some(tok) = existing_tok {
                    if prov != "unknown" {
                        let mut inner = self.inner.write();
                        let entry = inner.vault_provenance.entry(tok.clone()).or_default();
                        if entry.is_empty() || (entry.len() == 1 && entry[0] == "system") {
                            *entry = vec![prov.to_string()];
                        } else if !entry.contains(&prov.to_string()) {
                            entry.push(prov.to_string());
                        }
                    }
                    res = res.replace(&val, &tok);
                }
            }
        }
        res
    }

    pub fn resolve_secret_reference(
        &self,
        reference: &SecretRef,
        principal: &Principal,
        target_tool: &CanonicalToolId,
        argument_path: &ArgumentPath,
        policy: Option<&NativeDataPlanePolicy>,
    ) -> Result<SecretValue, SecurityPolicyError> {
        let inner = self.inner.read();
        // 1. Reference Authenticity & Active-Session Membership
        let meta = inner
            .manifest
            .get(&reference.0)
            .cloned()
            .ok_or_else(|| SecurityPolicyError::UnissuedToken(reference.0.clone()))?;

        // 2. Tenant & Session Ownership
        if meta.tenant_id != self.tenant_id || meta.session_id != self.session_id {
            return Err(SecurityPolicyError::TenantSessionMismatch {
                expected_tenant: self.tenant_id.clone(),
                actual_tenant: meta.tenant_id.clone(),
                expected_session: self.session_id.clone(),
                actual_session: meta.session_id.clone(),
            });
        }

        // 3. Calling Principal
        if meta.calling_principal != "*" && !fnmatch_simple(&principal.0, &meta.calling_principal) {
            return Err(SecurityPolicyError::UnauthorizedPrincipal {
                principal: principal.0.clone(),
                allowed: meta.calling_principal.clone(),
            });
        }

        // 4. Source Provenance & 5. Canonical Destination Tool
        if target_tool.0.is_empty() || target_tool.0 == "unnamed_tool" {
            return Err(SecurityPolicyError::UnauthorizedTargetTool {
                tool: target_tool.0.clone(),
                source_tool: meta.source_tool.clone(),
            });
        }

        if !meta.allowed_targets.is_empty() && !meta.allowed_targets.iter().any(|t| t == "*") {
            let matched = meta
                .allowed_targets
                .iter()
                .any(|p| fnmatch_simple(&target_tool.0, p));
            if !matched {
                return Err(SecurityPolicyError::UnauthorizedTargetTool {
                    tool: target_tool.0.clone(),
                    source_tool: meta.source_tool.clone(),
                });
            }
        }

        if let Some(pol) = policy {
            let origins = inner.vault_provenance.get(&reference.0);
            let allowed = match origins {
                Some(list) if !list.is_empty() => list
                    .iter()
                    .all(|src| pol.check_access_with_target(&principal.0, &target_tool.0, src)),
                _ => pol.check_access_with_target(&principal.0, &target_tool.0, &meta.source_tool),
            };
            if !allowed {
                return Err(SecurityPolicyError::UnauthorizedTargetTool {
                    tool: target_tool.0.clone(),
                    source_tool: meta.source_tool.clone(),
                });
            }
        }

        // 6. Permitted Argument Path
        let norm_path = argument_path.0.trim_start_matches("$.").to_string();
        if !meta.allowed_argument_paths.is_empty()
            && !meta.allowed_argument_paths.iter().any(|p| p == "*")
        {
            let matched = meta.allowed_argument_paths.iter().any(|p| {
                let norm_p = p.trim_start_matches("$.").to_string();
                norm_p == norm_path || p == &argument_path.0 || fnmatch_simple(&norm_path, &norm_p)
            });
            if !matched {
                return Err(SecurityPolicyError::UnauthorizedArgumentPath {
                    path: argument_path.0.clone(),
                    allowed: meta.allowed_argument_paths.clone(),
                });
            }
        }

        // 7. Expiration & Revocation
        if meta.revoked {
            return Err(SecurityPolicyError::TokenRevoked(reference.0.clone()));
        }
        let elapsed = current_timestamp_secs() - meta.created_at_secs;
        if elapsed > meta.ttl_secs {
            return Err(SecurityPolicyError::TokenExpired {
                token: reference.0.clone(),
                elapsed_secs: elapsed as u64,
                ttl_secs: meta.ttl_secs as u64,
            });
        }

        // 8. Sanitization Precedence
        let secret = inner.vault.get(&reference.0).cloned().unwrap_or_default();

        if let Some(pol) = policy {
            if pol.mask_secrets {
                let mut redacted = pol.sanitize(&secret);
                if redacted == secret {
                    redacted = "[REDACTED_SECRET]".to_string();
                }
                return Err(SecurityPolicyError::SanitizationOverride(redacted));
            }
            if pol.mask_pii || !pol.custom_patterns.is_empty() {
                let redacted = pol.sanitize(&secret);
                if redacted != secret {
                    return Err(SecurityPolicyError::SanitizationOverride(redacted));
                }
            }
        }

        Ok(SecretValue(secret))
    }

    pub fn resolve_json_capabilities(
        &self,
        val: &serde_json::Value,
        path: &str,
        principal: &Principal,
        target_tool: &CanonicalToolId,
        tool_backend: Option<&dyn crate::runner::ToolBackend>,
        policy: Option<&NativeDataPlanePolicy>,
    ) -> Result<serde_json::Value, SecurityPolicyError> {
        self.resolve_json_capabilities_with_context(
            val,
            path,
            principal,
            target_tool,
            tool_backend,
            policy,
        )
        .map_err(|failure| *failure.error)
    }

    pub fn resolve_json_capabilities_with_context(
        &self,
        val: &serde_json::Value,
        path: &str,
        principal: &Principal,
        target_tool: &CanonicalToolId,
        tool_backend: Option<&dyn crate::runner::ToolBackend>,
        policy: Option<&NativeDataPlanePolicy>,
    ) -> Result<serde_json::Value, SecurityPolicyFailure> {
        static SECRET_TOKEN_RE: OnceLock<Regex> = OnceLock::new();
        let tok_re =
            SECRET_TOKEN_RE.get_or_init(|| Regex::new(r"\[SECRET:[a-zA-Z0-9_-]+\]").unwrap());

        match val {
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    let sub_path = if path.is_empty() {
                        k.clone()
                    } else {
                        format!("{}.{}", path, k)
                    };
                    out.insert(
                        k.clone(),
                        self.resolve_json_capabilities_with_context(
                            v,
                            &sub_path,
                            principal,
                            target_tool,
                            tool_backend,
                            policy,
                        )?,
                    );
                }
                Ok(serde_json::Value::Object(out))
            }
            serde_json::Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for (i, v) in arr.iter().enumerate() {
                    let sub_path = format!("{}[{}]", path, i);
                    out.push(self.resolve_json_capabilities_with_context(
                        v,
                        &sub_path,
                        principal,
                        target_tool,
                        tool_backend,
                        policy,
                    )?);
                }
                Ok(serde_json::Value::Array(out))
            }
            serde_json::Value::String(s) => {
                if !s.contains("[SECRET:") {
                    if let Some(pol) = policy {
                        if pol.mask_secrets || pol.mask_pii || !pol.custom_patterns.is_empty() {
                            return Ok(serde_json::Value::String(pol.sanitize(s)));
                        }
                    }
                    return Ok(val.clone());
                }

                let tokens: Vec<String> = tok_re
                    .find_iter(s)
                    .map(|m| m.as_str().to_string())
                    .collect();

                let mut resolved_str = s.clone();

                for tok in tokens {
                    // 1. Anti-injection check: token must be present in active runtime-issued manifest
                    if !self.has_token(&tok) {
                        return Err(SecurityPolicyFailure {
                            error: Box::new(SecurityPolicyError::UnissuedToken(tok.clone())),
                            argument_path: path.to_string(),
                            marker: Some(tok),
                        });
                    }

                    // 2. Tool schema annotation check:
                    // Parameter schemas legitimately accepting secrets must declare:
                    // { "type": "string", "x-ish-secret-input": true }
                    if let Some(tool) = tool_backend {
                        if !tool.accepts_secret_at_path(path) {
                            return Err(SecurityPolicyFailure {
                                error: Box::new(
                                    SecurityPolicyError::SchemaMissingSecretAnnotation {
                                        tool: target_tool.0.clone(),
                                        path: path.to_string(),
                                    },
                                ),
                                argument_path: path.to_string(),
                                marker: Some(tok),
                            });
                        }
                    }

                    // 3. Resolve capability reference
                    match self.resolve_secret_reference(
                        &SecretRef(tok.clone()),
                        principal,
                        target_tool,
                        &ArgumentPath(path.to_string()),
                        policy,
                    ) {
                        Ok(sec) => {
                            resolved_str = resolved_str.replace(&tok, &sec.0);
                        }
                        Err(SecurityPolicyError::SanitizationOverride(redacted)) => {
                            resolved_str = resolved_str.replace(&tok, &redacted);
                        }
                        Err(err) => {
                            return Err(SecurityPolicyFailure {
                                error: Box::new(err),
                                argument_path: path.to_string(),
                                marker: Some(tok),
                            });
                        }
                    }
                }

                if let Some(pol) = policy {
                    if pol.mask_secrets || pol.mask_pii || !pol.custom_patterns.is_empty() {
                        resolved_str = pol.sanitize(&resolved_str);
                    }
                }

                Ok(serde_json::Value::String(resolved_str))
            }
            _ => Ok(val.clone()),
        }
    }

    pub fn unmask_str(&self, text: &str) -> String {
        self.unmask_str_with_policy(text, "agent", "*", None)
    }

    pub fn unmask_str_with_policy(
        &self,
        text: &str,
        calling_agent: &str,
        target_tool: &str,
        policy: Option<&NativeDataPlanePolicy>,
    ) -> String {
        let principal = Principal(calling_agent.to_string());
        let tool = CanonicalToolId(target_tool.to_string());
        let arg_path = ArgumentPath("*".to_string());

        static SECRET_TOKEN_RE: OnceLock<Regex> = OnceLock::new();
        let tok_re =
            SECRET_TOKEN_RE.get_or_init(|| Regex::new(r"\[SECRET:[a-zA-Z0-9_-]+\]").unwrap());

        let mut res = text.to_string();
        for mat in tok_re.find_iter(text) {
            let tok = mat.as_str();
            let sref = SecretRef(tok.to_string());
            match self.resolve_secret_reference(&sref, &principal, &tool, &arg_path, policy) {
                Ok(sec) => {
                    res = res.replace(tok, &sec.0);
                }
                Err(SecurityPolicyError::SanitizationOverride(redacted)) => {
                    res = res.replace(tok, &redacted);
                }
                Err(_) => {
                    // Unauthorized: leave masked
                }
            }
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::SecretMasker;

    #[test]
    fn overlapping_known_secrets_use_longest_match_and_round_trip() {
        let masker = SecretMasker::new(vec!["sk-abc".into(), "sk-abc-prod".into()]);
        let input = "keys: sk-abc-prod and sk-abc";
        let masked = masker.mask(input);

        assert!(!masked.contains("sk-abc-prod"));
        assert!(!masked.contains("sk-abc"));
        assert_eq!(masker.unmask_str(&masked), input);
    }
}

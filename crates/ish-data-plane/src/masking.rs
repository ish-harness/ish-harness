use super::guardrails::NativeDataPlanePolicy;
use super::redact::{is_masked, MIN_KNOWN};
use crate::permissions::fnmatch_simple;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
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
    /// The tokens of values that a text showed to be secret, which nobody registered.
    found: HashSet<String>,
    /// The values that are [`names_a_value`] and that only a form showed to be secret: each is hidden
    /// everywhere but where it [`stands_as_name`].
    as_names: HashSet<String>,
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

/// Never what it holds.
impl std::fmt::Debug for SecretMasker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretMasker").finish_non_exhaustive()
    }
}

impl Default for SecretMasker {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// Whether `value` is the word that names a value (`password = …`). Found as one, it is hidden everywhere
/// but where it [`stands_as_name`].
pub(crate) fn names_a_value(value: &str) -> bool {
    value.eq_ignore_ascii_case("password")
}

/// What may stand between a name and its `=`, or what is before a name, without changing what it is.
pub(crate) fn beside_a_name(c: char) -> bool {
    matches!(c, '"' | '\'' | '\\') || (c.is_whitespace() && c != '\n' && c != '\r')
}

/// Whether the word at `from..to` of `text` is there the name of a value and not one: `=` or `:` follows, and it
/// is a part of a longer name or stands where a field begins. `before` is what of the text came before `text`.
/// In doubt it is a value.
pub(crate) fn stands_as_name(before: &str, text: &str, from: usize, to: usize) -> bool {
    if !text[to..]
        .trim_start_matches(beside_a_name)
        .starts_with(['=', ':'])
    {
        return false;
    }
    let previous = text[..from].chars().next_back();
    let previous = previous.or_else(|| before.chars().next_back());
    if previous.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return true;
    }
    let mut head = text[..from].trim_end_matches(beside_a_name);
    if head.is_empty() {
        head = before.trim_end_matches(beside_a_name);
    }
    head.is_empty() || head.ends_with(['\n', '{', ',', ';', '&', '?', '('])
}

/// Whether the place `from..to` of a secret in `text` is a part of a longer word there, which is then
/// left as it is: so is a secret shorter than [`MIN_KNOWN`] bytes that letters, digits, `_` or `-` go on
/// before or after, as `x` in `x-large`. A longer one is found wherever it stands. `before` is what of the
/// text came before `text`. Every masker asks this.
pub(crate) fn inside_a_word(before: &str, text: &str, from: usize, to: usize) -> bool {
    if to - from >= MIN_KNOWN {
        return false;
    }
    let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    // the letter or digits of `\n` and `%3D` are no part of the word that follows them
    let escape = |head: &[u8]| match head {
        [.., b'\\', b'n' | b'r' | b't' | b'b' | b'f'] => true,
        [.., b'%', one, two] => one.is_ascii_hexdigit() && two.is_ascii_hexdigit(),
        _ => false,
    };
    let value = &text[from..to];
    let head = if from == 0 { before } else { &text[..from] };
    (value.starts_with(word) && head.ends_with(word) && !escape(head.as_bytes()))
        || (value.ends_with(word) && text[to..].starts_with(word))
}

/// `text` with `by` wherever `secret` stands in it, but [`inside_a_word`].
pub fn replace_secret<'a>(text: &'a str, secret: &str, by: &str) -> Cow<'a, str> {
    let mut places = places_of(text, secret, false).peekable();
    if secret.is_empty() || places.peek().is_none() {
        return Cow::Borrowed(text);
    }
    let mut replaced = String::with_capacity(text.len());
    let mut done = 0;
    for (from, to) in places {
        replaced.push_str(&text[done..from]);
        replaced.push_str(by);
        done = to;
    }
    replaced.push_str(&text[done..]);
    Cow::Owned(replaced)
}

/// The places of `value` in `text` but [`inside_a_word`]; with `as_name`, but for those where it
/// [`stands_as_name`].
fn places_of<'a>(
    text: &'a str,
    value: &'a str,
    as_name: bool,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let places = text
        .match_indices(value)
        .map(|(at, value)| (at, at + value.len()));
    places.filter(move |(from, to)| {
        !inside_a_word("", text, *from, *to) && (!as_name || !stands_as_name("", text, *from, *to))
    })
}

/// What `text` shows to be secret by its form, but for what is masked already, each with where it stands.
pub(crate) fn hits(text: &str) -> Vec<(usize, &str)> {
    let mut hits = Vec::new();
    for (pattern, group) in secret_patterns() {
        for captures in pattern.captures_iter(text) {
            let Some(hit) = captures.get(*group) else {
                continue;
            };
            if !is_masked(hit.as_str()) {
                hits.push((hit.start(), hit.as_str()));
            }
        }
    }
    hits
}

/// `places` in order, those that overlap as one.
pub(crate) fn joined(mut places: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    places.sort_unstable();
    places.dedup_by(|next, last| {
        let one = next.0 < last.1;
        if one {
            last.1 = last.1.max(next.1);
        }
        one
    });
    places
}

/// The shortest value a form finds, and so the shortest run of `*` in place of one.
const SHORTEST_FORM: usize = 8;
/// What must stand beside a run of `*` for the two to be taken for a secret.
const BESIDE: usize = 4;

/// The places in `text` where one of `values` stands, a part of it already masked in place by a
/// masker that knew only its form. It is known by the [`BESIDE`] bytes next to the masked part: a value of
/// which fewer are left on either side of it is not found.
pub(crate) fn half_masked<'a>(
    text: &str,
    values: impl Iterator<Item = &'a String>,
) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut runs = Vec::new();
    let mut at = 0;
    while let Some(from) = bytes[at..].iter().position(|byte| *byte == b'*') {
        let from = at + from;
        let long = bytes[from..].iter().take_while(|byte| **byte == b'*');
        at = from + long.count();
        if at - from >= SHORTEST_FORM {
            runs.push((from, at));
        }
    }
    let mut places = Vec::new();
    if runs.is_empty() {
        return places;
    }
    for value in values.map(|value| value.as_bytes()) {
        let mut pieces: HashMap<&[u8], Vec<usize>> = HashMap::new();
        for (at, piece) in value.windows(BESIDE).enumerate() {
            pieces.entry(piece).or_default().push(at);
        }
        let mut look = |beside: Option<usize>| {
            let Some(beside) = beside else { return };
            let piece = bytes.get(beside..beside + BESIDE);
            for at in piece
                .and_then(|piece| pieces.get(piece))
                .into_iter()
                .flatten()
            {
                let Some(from) = beside.checked_sub(*at) else {
                    continue;
                };
                let to = from + value.len();
                let same = bytes.get(from..to).is_some_and(|there| {
                    let mut both = there.iter().zip(value);
                    both.all(|(there, value)| there == value || *there == b'*')
                });
                if same && text.is_char_boundary(from) && text.is_char_boundary(to) {
                    places.push((from, to));
                }
            }
        };
        for (from, to) in &runs {
            look(from.checked_sub(BESIDE));
            look(Some(*to));
        }
    }
    places
}

/// A token in place of a secret.
fn secret_token_re() -> &'static Regex {
    static SECRET_TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    SECRET_TOKEN_RE.get_or_init(|| Regex::new(r"\[SECRET:[a-zA-Z0-9_-]+\]").unwrap())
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
            if !s.trim().is_empty() {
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

    /// Hides `secret` from now on; the answer is the token that stands for it. No length is too short here, but a
    /// session's events hide one under six bytes in the texts of a result only: in all of an event's payload it would
    /// change ids, times and words.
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
        let mut inner = self.inner.write();
        self.register_in(
            &mut inner,
            secret,
            provenance,
            calling_principal,
            allowed_targets,
            allowed_argument_paths,
            ttl_secs,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_in(
        &self,
        inner: &mut SecretMaskerInner,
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
        // Registered, it is hidden wherever it stands.
        inner.as_names.remove(secret);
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

    /// The registered secrets, in the order [`Self::mask`] replaces them (longest first).
    pub fn known_secrets(&self) -> Vec<String> {
        let mut known: Vec<String> = self.inner.read().reverse_vault.keys().cloned().collect();
        known.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        known
    }

    /// The secrets that were ever known, also those whose token was revoked: they stay secret. The second are
    /// those hidden everywhere but where they [`stands_as_name`].
    pub(crate) fn every_secret(&self) -> (Vec<String>, Vec<String>) {
        let inner = self.inner.read();
        let values = inner.vault.values().cloned();
        values.partition(|v| !inner.as_names.contains(v))
    }

    /// Whether both are clones of one masker.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Whether no clone is left with which a secret could be registered.
    pub(crate) fn is_last(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    /// `value` with every secret this masker knows written as its token again: what a call whose
    /// tokens were resolved may show of its arguments.
    pub fn with_tokens(&self, value: &serde_json::Value) -> serde_json::Value {
        let mut known: Vec<(String, String, bool)> = {
            let inner = self.inner.read();
            let vault = inner.reverse_vault.iter();
            vault
                .map(|(s, t)| (s.clone(), t.clone(), inner.as_names.contains(s)))
                .collect()
        };
        known.retain(|(secret, ..)| !secret.is_empty());
        known.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        fn replaced(text: &str, secret: &str, token: &str, as_name: bool) -> String {
            let mut replaced = String::with_capacity(text.len());
            let mut done = 0;
            for (from, to) in places_of(text, secret, as_name) {
                replaced.push_str(&text[done..from]);
                replaced.push_str(token);
                done = to;
            }
            replaced.push_str(&text[done..]);
            replaced
        }
        fn write(value: &serde_json::Value, known: &[(String, String, bool)]) -> serde_json::Value {
            match value {
                serde_json::Value::String(text) => serde_json::Value::String(
                    known
                        .iter()
                        .fold(text.clone(), |text, (secret, token, as_name)| {
                            replaced(&text, secret, token, *as_name)
                        }),
                ),
                serde_json::Value::Array(items) => {
                    items.iter().map(|item| write(item, known)).collect()
                }
                serde_json::Value::Object(members) => {
                    let mut members: serde_json::Map<_, _> = members
                        .iter()
                        .map(|(name, member)| (name.clone(), write(member, known)))
                        .collect();
                    crate::redact::mask_names(&mut members, &|name| {
                        known
                            .iter()
                            .fold(name.to_string(), |name, (secret, token, as_name)| {
                                replaced(&name, secret, token, *as_name)
                            })
                    });
                    serde_json::Value::Object(members)
                }
                other => other.clone(),
            }
        }
        write(value, &known)
    }

    /// Register what a text shows to be secret. It is given back only where every registered secret
    /// in it would be.
    fn register_found(&self, value: &str, provenance: &str) -> String {
        // One lock: a registration comes before this or after it, and what it says of the value stays.
        let mut inner = self.inner.write();
        let new = !inner.vault.values().any(|known| known == value);
        let everyone = vec!["*".to_string()];
        let token = self.register_in(
            &mut inner,
            value,
            provenance,
            "*",
            everyone.clone(),
            everyone,
            None,
        );
        inner.found.insert(token.clone());
        if new && names_a_value(value) {
            inner.as_names.insert(value.to_string());
        }
        token
    }

    /// The other secrets that stand in the value of `token` if a text showed it to be secret, as
    /// `(token, secret)`, the longest first. Also one that was registered later or revoked.
    fn contained_in(&self, token: &str) -> Vec<(String, String)> {
        let inner = self.inner.read();
        let Some(value) = inner
            .vault
            .get(token)
            .filter(|_| inner.found.contains(token))
        else {
            return Vec::new();
        };
        let within = inner.vault.iter().filter(|(_, secret)| {
            secret.len() < value.len()
                && !secret.is_empty()
                && places_of(value, secret, inner.as_names.contains(secret.as_str()))
                    .next()
                    .is_some()
        });
        let mut within: Vec<_> = within
            .map(|(token, secret)| (token.clone(), secret.clone()))
            .collect();
        within.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.cmp(b)));
        within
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
        // Found in the text as it came: a value may begin with a known one.
        let shown = hits(text);
        for &(_, hit) in &shown {
            if !self.inner.read().reverse_vault.contains_key(hit) {
                self.register_found(hit, prov);
            }
        }
        let places = {
            let inner = self.inner.read();
            // The tokens that stand in the text already are ours: nothing in them is a value.
            let values = inner.reverse_vault.keys().filter(|v| !v.is_empty());
            let mut places = joined(
                values
                    .flat_map(|v| places_of(text, v, inner.as_names.contains(v)))
                    .collect(),
            );
            if !places.is_empty() {
                let tokens: Vec<_> = secret_token_re()
                    .find_iter(text)
                    .filter(|token| inner.manifest.contains_key(token.as_str()))
                    .map(|token| (token.start(), token.end()))
                    .collect();
                places.retain(|(from, to)| {
                    !tokens
                        .iter()
                        .any(|token| token.0 <= *from && *to <= token.1)
                });
            }
            places
        };
        let mut masked = String::with_capacity(text.len());
        let mut done = 0;
        for (from, to) in places {
            let value = &text[from..to];
            let known = self.inner.read().reverse_vault.get(value).cloned();
            // Two values that overlap are one together.
            let token = known.unwrap_or_else(|| self.register_found(value, prov));
            if prov != "unknown" {
                let mut inner = self.inner.write();
                let entry = inner.vault_provenance.entry(token.clone()).or_default();
                if entry.is_empty() || (entry.len() == 1 && entry[0] == "system") {
                    *entry = vec![prov.to_string()];
                } else if !entry.iter().any(|one| one == prov) {
                    entry.push(prov.to_string());
                }
            }
            masked.push_str(&text[done..from]);
            masked.push_str(&token);
            done = to;
        }
        masked.push_str(&text[done..]);
        masked
    }

    pub fn resolve_secret_reference(
        &self,
        reference: &SecretRef,
        principal: &Principal,
        target_tool: &CanonicalToolId,
        argument_path: &ArgumentPath,
        policy: Option<&NativeDataPlanePolicy>,
    ) -> Result<SecretValue, SecurityPolicyError> {
        let mut hidden = Vec::new();
        for (token, secret) in self.contained_in(&reference.0) {
            let part = SecretRef(token);
            match self.resolve_secret_reference(
                &part,
                principal,
                target_tool,
                argument_path,
                policy,
            ) {
                Ok(_) => {}
                Err(SecurityPolicyError::SanitizationOverride(shown)) => {
                    hidden.push((secret, shown))
                }
                Err(refused) => return Err(refused),
            }
        }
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
        if !hidden.is_empty() {
            // the value, without what may not be shown of the secrets in it
            let shown = (hidden.iter()).fold(secret, |value, (part, shown)| {
                replace_secret(&value, part, shown).into_owned()
            });
            return Err(SecurityPolicyError::SanitizationOverride(shown));
        }

        Ok(SecretValue(secret))
    }

    pub fn resolve_json_capabilities(
        &self,
        val: &serde_json::Value,
        path: &str,
        principal: &Principal,
        target_tool: &CanonicalToolId,
        tool_backend: Option<&dyn crate::tool_backend::ToolBackend>,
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
        tool_backend: Option<&dyn crate::tool_backend::ToolBackend>,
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
    fn a_captured_key_word_is_not_hidden_where_it_names_a_value() {
        let masker = SecretMasker::default();
        let masked = masker.mask(r#"password = "password""#);
        let token = masked
            .strip_prefix(r#"password = ""#)
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or_else(|| panic!("{masked}"));
        assert!(masker.has_token(token), "{masked}");
        assert_eq!(masker.mask("password: none"), "password: none");
        assert_eq!(
            masker.mask(r#"password="password""#),
            format!(r#"password="{token}""#)
        );
        let arguments = serde_json::json!({"note": "the password"});
        let hidden = serde_json::json!({"note": format!("the {token}")});
        assert_eq!(masker.with_tokens(&arguments), hidden);
        let redactor = crate::redact::Redactor::from(&masker);
        assert_eq!(redactor.mask("password: none"), "password: none");
    }

    #[test]
    fn a_key_word_that_a_text_showed_to_be_secret_stays_hidden_wherever_it_is_no_name() {
        let masker = SecretMasker::default();
        let masked = masker.mask(r#"password="password""#);
        let token = &masked[r#"password=""#.len()..masked.len() - 1];
        let redactor = crate::redact::Redactor::from(&masker);
        for (text, name, rest) in [
            ("password", "", ""),
            ("logged in with password", "logged in with ", ""),
            ("user:password:0", "user:", ":0"),
            ("echo password", "echo ", ""),
            (
                "the secret is password: keep it",
                "the secret is ",
                ": keep it",
            ),
        ] {
            assert_eq!(masker.mask(text), format!("{name}{token}{rest}"));
            assert_eq!(redactor.mask(text), format!("{name}[redacted]{rest}"));
            let arguments = serde_json::json!({"note": text});
            let shown = serde_json::json!({"note": format!("{name}{token}{rest}")});
            assert_eq!(masker.with_tokens(&arguments), shown);
        }
        for text in ["password: none", r#"{"password": 1}"#, "db_password=1"] {
            assert_eq!(masker.mask(text), text);
            assert_eq!(redactor.mask(text), text);
        }
    }

    #[test]
    fn a_key_word_registered_while_a_text_shows_it_is_hidden_everywhere() {
        for _ in 0..3000 {
            let masker = SecretMasker::default();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    masker.mask(r#"password = "password""#)
                });
                start.wait();
                masker.register("password");
            });
            let masked = masker.mask("password: none");
            assert!(masked.starts_with("[SECRET:"), "{masked}");
        }
    }

    #[test]
    fn a_given_secret_is_hidden_however_short_and_also_as_a_name() {
        let masker = SecretMasker::new(vec!["q7z4m2".into(), "k9".into()]);
        let shown = masker.mask("q7z4m2 k9");
        assert!(
            !shown.contains("q7z4m2") && !shown.contains("k9"),
            "{shown}"
        );
        let arguments = serde_json::json!({"q7z4m2": "found"});
        let shown = masker.with_tokens(&arguments).to_string();
        assert!(!shown.contains("q7z4m2"), "{shown}");
    }

    #[test]
    fn a_registered_key_word_is_hidden_everywhere_also_after_a_text_showed_it() {
        let masker = SecretMasker::default();
        masker.mask(r#"password = "password""#);
        let token = masker.register("password");
        assert_eq!(masker.mask("password: none"), format!("{token}: none"));
    }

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

#[cfg(test)]
mod in_place_tests {
    use super::SecretMasker;
    use crate::redact::Redactor;

    #[test]
    fn a_text_masked_in_place_keeps_its_length_and_makes_no_token() {
        let known = "correct-horse";
        let form = format!("sk-{}", "a1".repeat(12));
        let masker = SecretMasker::new(vec![known.to_string()]);
        let text = format!("é {known} and {form}, password = 'p4ssw0rd' {known}.");
        let masked = Redactor::from(&masker).mask_in_place(&text);
        assert_eq!(masked.len(), text.len());
        assert_eq!(
            masked,
            format!(
                "é {k} and {f}, password = '********' {k}.",
                k = "*".repeat(known.len()),
                f = "*".repeat(form.len())
            )
        );
        assert!(!masker.has_token(&form));
        assert_eq!(
            Redactor::from(&masker).mask_in_place("plain words"),
            "plain words"
        );
    }

    /// A key that begins with a known one leaves nothing of itself, whichever is seen first.
    #[test]
    fn a_secret_that_begins_with_a_known_one_is_masked_whole() {
        let short = format!("sk-{}", "a".repeat(24));
        let long = format!("{short}Zq9");
        let both = format!("one {short} two {long} three {short}");
        let stars = |n: usize| "*".repeat(n);

        let masker = SecretMasker::default();
        let masked = masker.mask(&both);
        assert!(
            !masked.contains("Zq9") && !masked.contains("sk-"),
            "{masked}"
        );
        assert_eq!(masker.unmask_str(&masked), both);
        let in_place = Redactor::default().mask_in_place(&both);
        let n = short.len();
        let expected = format!("one {} two {} three {}", stars(n), stars(n + 3), stars(n));
        assert_eq!(in_place, expected);

        let masker = SecretMasker::default();
        masker.mask(&short);
        assert_eq!(Redactor::from(&masker).mask_in_place(&long), stars(n + 3));
        let masked = masker.mask(&long);
        assert!(!masked.contains("Zq9"), "{masked}");
        assert_eq!(masker.unmask_str(&masked), long);
        assert_eq!(masker.mask(&masked), masked, "a token is masked again");
    }

    /// What was masked before, by this masker or by a session, is no secret of its own.
    #[test]
    fn a_mask_is_not_masked_again() {
        let masker = SecretMasker::default();
        let redactor = Redactor::from(&masker);
        for text in [
            "password: \"[redacted]\" and [redacted]",
            "token = '[SECRET:ab12cd]' and [SECRET:ab12cd]",
            "secret='*********' and *********",
        ] {
            assert_eq!(masker.mask(text), text);
            assert_eq!(redactor.mask(text), text);
            assert_eq!(redactor.mask_in_place(text), text);
        }
        assert_eq!(masker.known_secrets(), Vec::<String>::new());
    }

    /// Known values that overlap leave nothing of either.
    #[test]
    fn values_that_overlap_are_masked_together() {
        let masker = SecretMasker::new(vec!["abcdefgh".into(), "ghijklmn".into()]);
        let text = "x abcdefghijklmn y";
        let masked = masker.mask(text);
        // The whole run becomes one placeholder. Its tag is hex, so it may spell
        // letters of a value: check the shape, not the letters.
        let tag = masked
            .strip_prefix("x [SECRET:")
            .and_then(|rest| rest.strip_suffix("] y"));
        assert!(
            tag.is_some_and(|tag| tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_hexdigit())),
            "{masked}"
        );
        assert_eq!(masker.unmask_str(&masked), text);
        assert_eq!(
            Redactor::from(&masker).mask_in_place(text),
            format!("x {} y", "*".repeat(14))
        );
    }

    /// A value found by its form around a registered secret is given back only where that is.
    #[test]
    fn what_holds_a_restricted_secret_is_restricted_with_it() {
        let secret = "restricted-value-0123456789";
        let masker = SecretMasker::default();
        let only = vec!["deploy".to_string()];
        let token = masker.register_capability(secret, "vault", "*", only, vec!["*".into()], None);
        let text = format!("Authorization: Bearer {secret}");
        let masked = masker.mask(&text);
        assert!(!masked.contains("restricted"), "{masked}");
        assert_eq!(
            masker.unmask_str_with_policy(&masked, "agent", "shell", None),
            masked
        );
        assert_eq!(
            masker.unmask_str_with_policy(&masked, "agent", "deploy", None),
            text
        );
        masker.revoke_token(&token);
        assert_eq!(
            masker.unmask_str_with_policy(&masked, "agent", "deploy", None),
            masked
        );
    }

    /// Also one that is registered after the value around it was found.
    #[test]
    fn a_secret_registered_later_restricts_what_holds_it() {
        let secret = "restricted-value-0123456789";
        let masker = SecretMasker::default();
        let masked = masker.mask(&format!("Authorization: Bearer {secret}"));
        let only = vec!["deploy".to_string()];
        masker.register_capability(secret, "vault", "*", only, vec!["*".into()], None);
        let given = |tool| masker.unmask_str_with_policy(&masked, "agent", tool, None);
        assert_eq!(given("shell"), masked);
        assert!(given("deploy").contains(secret));
    }

    /// What a policy shows in place of a secret stands in the value around it too.
    #[test]
    fn a_value_is_shown_with_what_is_hidden_of_a_secret_in_it() {
        let secret = "customer-4711-0123456789";
        let masker = SecretMasker::new(vec![secret.into()]);
        let masked = masker.mask(&format!("Bearer {secret}.tail"));
        let policy = crate::guardrails::NativeDataPlanePolicy {
            rules: Vec::new(),
            default_mode: "allow".into(),
            mask_secrets: false,
            mask_pii: false,
            // only the secret by itself
            custom_patterns: vec![("^customer-.*$".into(), "<customer>".into())],
        };
        let shown = masker.unmask_str_with_policy(&masked, "agent", "deploy", Some(&policy));
        assert_eq!(shown, "Bearer <customer>.tail");
    }
}

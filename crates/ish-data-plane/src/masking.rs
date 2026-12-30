use super::guardrails::NativeDataPlanePolicy;
use super::redact::{is_masked, MIN_KNOWN};
use crate::permissions::fnmatch_simple;
use aho_corasick::AhoCorasick;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::SystemTime;
use subtle::ConstantTimeEq;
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

impl SecretMetadata {
    /// Whether the token is revoked, or past the time it was given, at `now`.
    fn is_dead(&self, now: f64) -> bool {
        self.revoked || now - self.created_at_secs > self.ttl_secs
    }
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

/// What looks like a secret without being registered and is secret from its first letter to its
/// last. Each has its open form in [`crate::redact`], as the quoted value of a named secret does.
fn secret_patterns() -> &'static [Regex] {
    static SECRET_MASK_RE: OnceLock<Vec<Regex>> = OnceLock::new();
    SECRET_MASK_RE.get_or_init(|| {
        [
            r"sk-[a-zA-Z0-9_-]{20,}",
            r"Bearer\s+[a-zA-Z0-9_\-\.]{20,}",
            r"ghp_[a-zA-Z0-9]{36}",
            r"AKIA[0-9A-Z]{16}",
            // A private key: a whole block, or the beginning of one.
            concat!(
                r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----(?:",
                r"(?:-{0,4}[^-])*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----",
                r"|(?:\\[rn]|[A-Za-z0-9+/=\s])*[A-Za-z0-9+/=]{40}(?:\\[rn]|[A-Za-z0-9+/=\s])*)",
            ),
        ]
        .into_iter()
        .map(|pattern| Regex::new(pattern).expect("a constant pattern"))
        .collect()
    })
}

/// The name of a secret and the quote that opens its value, such as `token = "`.
fn named_openings() -> &'static Regex {
    static OPENING: OnceLock<Regex> = OnceLock::new();
    OPENING.get_or_init(|| {
        // The quote after the name is the one that closes a JSON key.
        Regex::new(r#"(?i)(?:api[_-]?key|secret|password|token)['"]?\s*[:=]\s*['"]"#)
            .expect("a constant pattern")
    })
}

/// Where the quotes that close values are, for openings asked about in their order: the text is
/// read once for each kind of quote, however many openings there are.
#[derive(Default)]
struct Closers {
    /// The last answer for `"` and for `'`.
    found: [Option<Option<usize>>; 2],
}

impl Closers {
    /// The first `quote` at or after `from` that is not escaped: the backslashes right before it
    /// are an even number.
    fn after(&mut self, text: &str, from: usize, quote: char) -> Option<usize> {
        let found = &mut self.found[usize::from(quote == '\'')];
        match *found {
            Some(None) => None,
            Some(Some(at)) if at >= from => Some(at),
            _ => {
                let escaped = |at: usize| {
                    let before = text.as_bytes()[..at].iter().rev();
                    before.take_while(|byte| **byte == b'\\').count() % 2 == 1
                };
                let at = text[from..]
                    .match_indices(quote)
                    .map(|(at, _)| from + at)
                    .find(|at| !escaped(*at));
                *found = Some(at);
                at
            }
        }
    }
}

/// The quote at the end of an opening.
fn quote_of(text: &str, opening: &regex::Match<'_>) -> char {
    char::from(text.as_bytes()[opening.end() - 1])
}

/// The quoted values of named secrets in `text`: where each stands with its name and closing
/// quote, and the value. A value ends at the first quote of the kind that opened it that is not
/// escaped. Where none follows, it ends at the first quote of either kind.
fn named_values(text: &str) -> impl Iterator<Item = (Range<usize>, Range<usize>)> + '_ {
    let mut closers = Closers::default();
    named_openings().find_iter(text).filter_map(move |opening| {
        let from = opening.end();
        let to = closers
            .after(text, from, quote_of(text, &opening))
            .or_else(|| text[from..].find(['"', '\'']).map(|at| from + at))?;
        // A shorter value is taken for no secret.
        text[from..to].chars().nth(7)?;
        Some((opening.start()..to + 1, from..to))
    })
}

/// The first quoted value of a named secret that no quote of its kind has closed yet: where its
/// name begins, and where the value does.
pub(crate) fn open_named_value(text: &str) -> Option<(usize, usize)> {
    let mut closers = Closers::default();
    named_openings()
        .find_iter(text)
        .find(|opening| {
            let quote = quote_of(text, opening);
            closers.after(text, opening.end(), quote).is_none()
        })
        .map(|opening| (opening.start(), opening.end()))
}

/// What `text` shows to be secret by its form: where each form stands, and the secret in it.
pub(crate) fn secret_forms(text: &str) -> impl Iterator<Item = (Range<usize>, Range<usize>)> + '_ {
    let patterns = secret_patterns().iter();
    patterns
        .flat_map(|pattern| pattern.find_iter(text))
        .map(|found| (found.range(), found.range()))
        .chain(named_values(text))
}

/// The rounds of the hash of a verifier: a guess at a secret from a stored approval pause costs as much.
const VERIFIER_ROUNDS: u32 = 100_000;

/// What a stored approval pause keeps of the secrets behind the placeholders in its arguments, so that
/// another process that has the same secrets can put them back: for each placeholder a slow hash of its
/// secret, salted at random for the pause. It holds no secret, and belongs in the stored pause only.
#[derive(Clone)]
pub struct SecretVerifiers {
    salt: String,
    by_token: BTreeMap<String, String>,
}

/// Never what it holds.
impl std::fmt::Debug for SecretVerifiers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretVerifiers").finish_non_exhaustive()
    }
}

impl SecretVerifiers {
    /// As the stored pause writes them.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "salt": self.salt, "by_token": self.by_token })
    }

    /// Read back from what [`Self::to_json`] wrote.
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            salt: value["salt"].as_str()?.to_string(),
            by_token: BTreeMap::deserialize(&value["by_token"]).ok()?,
        })
    }

    /// Whether there is a verifier for `token`.
    pub fn covers(&self, token: &str) -> bool {
        self.by_token.contains_key(token)
    }

    fn hash(secret: &str, salt: &str) -> [u8; 32] {
        #[cfg(test)]
        HASHES.with(|hashes| hashes.set(hashes.get() + 1));
        let mut hash = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(
            secret.as_bytes(),
            salt.as_bytes(),
            VERIFIER_ROUNDS,
            &mut hash,
        );
        hash
    }

    /// Whether `secret` is the one behind `token`; `hashes` keeps what was hashed, by salt and secret.
    fn fits<'a>(&'a self, token: &str, secret: &'a str, hashes: &mut Hashes<'a>) -> bool {
        self.by_token.get(token).is_some_and(|stored| {
            let hash = hashes
                .entry((&self.salt, secret))
                .or_insert_with(|| hex_of(&Self::hash(secret, &self.salt)));
            bool::from(hash.as_bytes().ct_eq(stored.as_bytes()))
        })
    }
}

/// The hash of each secret with each salt it was asked for.
type Hashes<'a> = HashMap<(&'a str, &'a str), String>;

#[cfg(test)]
thread_local! {
    static HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The placeholders that stand in the texts and member names of `value`.
pub fn secret_tokens_in(value: &serde_json::Value) -> BTreeSet<String> {
    fn collect(value: &serde_json::Value, found: &mut BTreeSet<String>) {
        let mut text = |text: &str| {
            let tokens = secret_token_re().find_iter(text);
            found.extend(tokens.map(|token| token.as_str().to_string()));
        };
        match value {
            serde_json::Value::String(one) => text(one),
            serde_json::Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
            serde_json::Value::Object(members) => {
                members.keys().for_each(|name| text(name));
                members.values().for_each(|member| collect(member, found));
            }
            _ => {}
        }
    }
    let mut found = BTreeSet::new();
    collect(value, &mut found);
    found
}

/// A token that says nothing of its secret. Six digits are short: one in use is not given out again.
fn random_token(inner: &SecretMaskerInner) -> String {
    free_token(|token| inner.manifest.contains_key(token))
}

/// A token that is not `taken`: of six digits, or of more where those are hard to find.
fn free_token(taken: impl Fn(&str) -> bool) -> String {
    let mut digits = 6;
    loop {
        for _ in 0..16 {
            let token = format!(
                "[SECRET:{}]",
                &Uuid::new_v4().simple().to_string()[..digits]
            );
            if !taken(&token) {
                return token;
            }
        }
        digits = (digits + 2).min(32);
    }
}

/// How many values that only their form showed a masker keeps.
const MAX_FOUND: usize = 10_000;

#[derive(Default)]
struct SecretMaskerInner {
    /// The tokens of values that a text showed to be secret, which nobody registered.
    found: HashSet<String>,
    /// The tokens a text was the first to give, the oldest first: those that may be forgotten.
    oldest_found: VecDeque<String>,
    /// The tokens somebody registered, and those a paused call holds: their values are never forgotten.
    registered: HashSet<String>,
    paused: HashSet<String>,
    /// The values that are [`names_a_value`] and that only a form showed to be secret: each is hidden
    /// everywhere but where it [`stands_as_name`].
    as_names: HashSet<String>,
    vault: HashMap<String, String>,
    reverse_vault: HashMap<String, String>,
    /// The values of `reverse_vault`, which none leaves, in the order they came.
    values: Vec<String>,
    /// Finds the first so many of `values` in one pass over a text, see [`Self::index_values`].
    index: Option<(AhoCorasick, usize)>,
    vault_provenance: HashMap<String, Vec<String>>,
    manifest: HashMap<String, SecretMetadata>,
}

/// The values that are searched one by one before they are worth a new index.
const UNINDEXED: usize = 32;

impl SecretMaskerInner {
    /// Index the values again when more came since the last time than an eighth of what is
    /// indexed: each value is then indexed a bounded number of times however many come.
    /// Forget the oldest values that only their form showed, down to seven eighths of `most`, when there
    /// are more than `most` of them. Never one that was registered, revoked or stands in a paused call.
    fn forget_found(&mut self, most: usize) {
        if self.oldest_found.len() <= most {
            return;
        }
        let mut forgotten = HashSet::new();
        while self.oldest_found.len() > most - most / 8 {
            let Some(token) = self.oldest_found.pop_front() else {
                break;
            };
            let Some(secret) = self.vault.get(&token) else {
                continue;
            };
            let current = self.reverse_vault.get(secret);
            let kept = [Some(&token), current].into_iter().flatten().any(|one| {
                self.registered.contains(one)
                    || self.paused.contains(one)
                    || self.manifest.get(one).is_some_and(|meta| meta.revoked)
            });
            if !kept {
                forgotten.insert(secret.clone());
            }
        }
        if forgotten.is_empty() {
            return;
        }
        let tokens: Vec<String> = (self.vault.iter())
            .filter(|(_, secret)| forgotten.contains(*secret))
            .map(|(token, _)| token.clone())
            .collect();
        for token in tokens {
            self.vault.remove(&token);
            self.manifest.remove(&token);
            self.vault_provenance.remove(&token);
            self.found.remove(&token);
        }
        for secret in &forgotten {
            self.reverse_vault.remove(secret);
            self.as_names.remove(secret);
        }
        self.values.retain(|value| !forgotten.contains(value));
        self.index = None;
    }

    fn index_values(&mut self) {
        let indexed = self.index.as_ref().map_or(0, |(_, count)| *count);
        if self.values.len() - indexed <= UNINDEXED.max(indexed / 8) {
            return;
        }
        // One that cannot be built leaves the values to be searched one by one.
        if let Ok(index) = AhoCorasick::new(&self.values) {
            self.index = Some((index, self.values.len()));
        }
    }

    /// The places in `text` of every value, as [`places_of`] gives them for each.
    fn places_of_all(&self, text: &str) -> Vec<(usize, usize)> {
        let mut places = Vec::new();
        let mut indexed = 0;
        if let Some((index, count)) = &self.index {
            indexed = *count;
            // Where the last place of a value ended: a value is not found overlapping itself.
            let mut ends: HashMap<usize, usize> = HashMap::new();
            for found in index.find_overlapping_iter(text) {
                let value = found.pattern().as_usize();
                let end = ends.entry(value).or_default();
                if found.start() < *end {
                    continue;
                }
                *end = found.end();
                let (from, to) = (found.start(), found.end());
                if !inside_a_word("", text, from, to)
                    && !(self.as_names.contains(&self.values[value])
                        && stands_as_name("", text, from, to))
                {
                    places.push((from, to));
                }
            }
        }
        for value in &self.values[indexed..] {
            places.extend(places_of(text, value, self.as_names.contains(value)));
        }
        places
    }
}

#[derive(Clone)]
pub struct SecretMasker {
    pub session_id: String,
    pub tenant_id: String,
    /// Seconds a token works, infinite where no time was given.
    pub default_ttl_secs: f64,
    inner: Arc<RwLock<SecretMaskerInner>>,
    /// The time in seconds.
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    max_found: usize,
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

/// Whether a member of this name holds a secret, as the name before a quoted value does in a text.
pub(crate) fn names_a_secret(name: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    let name_re = NAME.get_or_init(|| {
        Regex::new(r"(?i)(?:api[_-]?key|secret|password|token)\z").expect("a constant pattern")
    });
    name_re.is_match(name)
}

/// What `text` shows to be secret by its form, but for what is masked already, each with where it stands.
pub(crate) fn hits(text: &str) -> Vec<(usize, &str)> {
    let mut hits = Vec::new();
    for (_, secret) in secret_forms(text) {
        let hit = &text[secret.clone()];
        if !is_masked(hit) {
            hits.push((secret.start, hit));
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
    // Every piece of every value, so that each run is looked at once however many values there are.
    let values: Vec<&[u8]> = values.map(|value| value.as_bytes()).collect();
    let mut pieces: HashMap<&[u8], Vec<(usize, usize)>> = HashMap::new();
    for (value, bytes) in values.iter().enumerate() {
        for (at, piece) in bytes.windows(BESIDE).enumerate() {
            pieces.entry(piece).or_default().push((value, at));
        }
    }
    let mut look = |beside: Option<usize>| {
        let Some(beside) = beside else { return };
        let piece = bytes.get(beside..beside + BESIDE);
        for (value, at) in piece
            .and_then(|piece| pieces.get(piece))
            .into_iter()
            .flatten()
        {
            let value = values[*value];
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
            f64::INFINITY,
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
            clock: Arc::new(current_timestamp_secs),
            max_found: MAX_FOUND,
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
        let inner = self.inner.read();
        let meta = inner.manifest.get(token);
        meta.is_some_and(|meta| !meta.is_dead((self.clock)()))
    }

    pub fn revoke_token(&self, token: &str) -> bool {
        // The value stays known: a revoked token is not delivered, and what it stood for stays hidden.
        match self.inner.write().manifest.get_mut(token) {
            Some(meta) => {
                meta.revoked = true;
                true
            }
            None => false,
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
        let token = random_token(&inner);
        let token = self.register_in(
            &mut inner,
            token,
            secret,
            provenance,
            calling_principal,
            allowed_targets,
            allowed_argument_paths,
            ttl_secs,
        );
        inner.registered.insert(token.clone());
        token
    }

    #[allow(clippy::too_many_arguments)]
    fn register_in(
        &self,
        inner: &mut SecretMaskerInner,
        // the token a secret that is new to this masker gets
        tok: String,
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
        // A value whose token no longer works and that is registered again gets a new one.
        let now = (self.clock)();
        let existing = inner.reverse_vault.get(secret).cloned();
        let existing =
            existing.filter(|token| !inner.manifest.get(token).is_some_and(|m| m.is_dead(now)));
        if let Some(existing) = existing {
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

        inner.vault.insert(tok.clone(), secret.to_string());
        let before = inner.reverse_vault.insert(secret.to_string(), tok.clone());
        if before.is_none() && !secret.is_empty() {
            inner.values.push(secret.to_string());
        }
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
            created_at_secs: now,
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

    /// The verifiers of the secrets behind the placeholders in `value`, with a new salt. `None` where
    /// no placeholder of this masker stands in it. A placeholder of an earlier process is named in
    /// `taken` with this masker's placeholder of its secret.
    pub fn verifiers_for(
        &self,
        value: &serde_json::Value,
        taken: &BTreeMap<String, String>,
    ) -> Option<SecretVerifiers> {
        let known: Vec<(String, String)> = {
            let mut inner = self.inner.write();
            let tokens = secret_tokens_in(value).into_iter();
            tokens
                .filter_map(|token| {
                    let mine = taken.get(&token).unwrap_or(&token);
                    let secret = inner.vault.get(mine)?.clone();
                    inner.paused.insert(mine.clone());
                    Some((secret, token))
                })
                .collect()
        };
        if known.is_empty() {
            return None;
        }
        let salt = Uuid::new_v4().simple().to_string();
        let by_token = known
            .into_iter()
            .map(|(secret, token)| (token, hex_of(&SecretVerifiers::hash(&secret, &salt))))
            .collect();
        Some(SecretVerifiers { salt, by_token })
    }

    /// `value` with the placeholders of a stored pause written as this masker's placeholders of the
    /// same secrets, and which was written as which; whether a secret may be given is then decided as
    /// for any other. `stored` holds for each placeholder the verifiers that speak of it; one without is
    /// left as it is.
    ///
    /// # Errors
    /// The placeholder for whose verifiers no secret of this masker, or more than one, fits.
    pub fn take_over(
        &self,
        value: &serde_json::Value,
        stored: &BTreeMap<String, Vec<SecretVerifiers>>,
    ) -> Result<(serde_json::Value, BTreeMap<String, String>), String> {
        let known: Vec<(String, String)> = {
            let inner = self.inner.read();
            let all = inner.reverse_vault.iter();
            all.map(|(secret, token)| (secret.clone(), token.clone()))
                .collect()
        };
        let mut own = BTreeMap::new();
        // The salt is one pause's: every placeholder of it asks for the same hashes.
        let mut hashes = Hashes::new();
        for token in secret_tokens_in(value) {
            let Some(verifiers) = stored.get(&token).filter(|all| !all.is_empty()) else {
                continue;
            };
            let mut fitting = known.iter().filter(|(secret, _)| {
                (verifiers.iter()).all(|one| one.fits(&token, secret, &mut hashes))
            });
            match (fitting.next(), fitting.next()) {
                (Some((_, mine)), None) => own.insert(token, mine.clone()),
                _ => return Err(token),
            };
        }
        self.inner.write().paused.extend(own.values().cloned());
        fn write(value: &serde_json::Value, own: &BTreeMap<String, String>) -> serde_json::Value {
            // in one pass: a new placeholder may be spelled as another of the old ones
            let text = |text: &str| {
                let tokens = secret_token_re().replace_all(text, |found: &regex::Captures<'_>| {
                    own.get(&found[0])
                        .map_or(&found[0], String::as_str)
                        .to_string()
                });
                tokens.into_owned()
            };
            match value {
                serde_json::Value::String(one) => serde_json::Value::String(text(one)),
                serde_json::Value::Array(items) => {
                    items.iter().map(|item| write(item, own)).collect()
                }
                serde_json::Value::Object(members) => serde_json::Value::Object(
                    members
                        .iter()
                        .map(|(name, member)| (text(name), write(member, own)))
                        .collect(),
                ),
                other => other.clone(),
            }
        }
        Ok((write(value, &own), own))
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
        let new = !inner.reverse_vault.contains_key(value);
        let everyone = vec!["*".to_string()];
        let random = random_token(&inner);
        let token = self.register_in(
            &mut inner,
            random,
            value,
            provenance,
            "*",
            everyone.clone(),
            everyone,
            None,
        );
        inner.found.insert(token.clone());
        if new {
            inner.oldest_found.push_back(token.clone());
        }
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
        // Before this text: what it shows must all stay known until it is masked.
        self.inner.write().forget_found(self.max_found);
        // Found in the text as it came: a value may begin with a known one.
        let shown = hits(text);
        for &(_, hit) in &shown {
            if !self.inner.read().reverse_vault.contains_key(hit) {
                self.register_found(hit, prov);
            }
        }
        self.inner.write().index_values();
        let places = {
            let inner = self.inner.read();
            let mut places = joined(inner.places_of_all(text));
            if !places.is_empty() {
                // The tokens that stand in the text already are ours: nothing in them is a value.
                let tokens: Vec<_> = secret_token_re()
                    .find_iter(text)
                    .filter(|token| inner.manifest.contains_key(token.as_str()))
                    .map(|token| (token.start(), token.end()))
                    .collect();
                places.retain(|(from, to)| {
                    let before = tokens.partition_point(|token| token.0 <= *from);
                    before == 0 || tokens[before - 1].1 < *to
                });
            }
            places
        };
        let mut masked = String::with_capacity(text.len());
        let mut done = 0;
        for (from, to) in places {
            let value = &text[from..to];
            let known = {
                let inner = self.inner.read();
                let token = inner.reverse_vault.get(value);
                token.map(|token| {
                    let meta = inner.manifest.get(token);
                    let dead = meta.is_some_and(|meta| meta.is_dead((self.clock)()));
                    (token.clone(), dead)
                })
            };
            // A token that no longer works is not written, and no other is made for its value here: it
            // would be one for every tool, whatever the old one was for.
            if matches!(known, Some((_, true))) {
                masked.push_str(&text[done..from]);
                masked.push_str(crate::redact::REDACTED);
                done = to;
                continue;
            }
            // Two values that overlap are one together.
            let token = match known {
                Some((token, _)) => token,
                None => self.register_found(value, prov),
            };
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
        let elapsed = (self.clock)() - meta.created_at_secs;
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
    fn a_value_stays_hidden_after_its_token_is_revoked() {
        let masker = SecretMasker::default();
        let token = masker.register("tr0ub4dor-and-3");
        assert!(masker.revoke_token(&token));
        assert_eq!(masker.mask("it is tr0ub4dor-and-3"), "it is [redacted]");
        assert!(!masker.is_valid_token(&token));
        // Registered again, it has a token that works.
        let again = masker.register("tr0ub4dor-and-3");
        assert_ne!(again, token);
        assert!(masker.is_valid_token(&again));
        assert_eq!(
            masker.mask("it is tr0ub4dor-and-3"),
            format!("it is {again}")
        );
    }

    /// Among 20,000 tokens of six hex digits about a dozen draws repeat one.
    #[test]
    fn no_two_values_get_the_same_token() {
        let masker = SecretMasker::default();
        let tokens: std::collections::HashSet<String> = (0..20_000)
            .map(|at| masker.register(&format!("secret-value-{at:05}")))
            .collect();
        assert_eq!(tokens.len(), 20_000);
    }

    /// Masking a text does not take longer in step with the number of values that are known.
    #[test]
    fn masking_does_not_slow_down_with_each_known_value() {
        let took = |values: usize| {
            let masker = SecretMasker::default();
            for at in 0..values {
                masker.register(&format!("secret-value-{at:06}"));
            }
            let text = "nothing in this line is a secret value ".repeat(100);
            assert_eq!(masker.mask(&text), text);
            let started = std::time::Instant::now();
            for _ in 0..50 {
                assert_eq!(masker.mask(&text), text);
            }
            started.elapsed()
        };
        let (few, many) = (took(100), took(30_000));
        let most = few * 10 + std::time::Duration::from_millis(200);
        assert!(many < most, "{few:?} for 100 values, {many:?} for 30,000");
    }

    /// Indexed or not yet, the same places are found.
    #[test]
    fn indexed_values_are_found_as_each_alone_is() {
        let masker = SecretMasker::default();
        let mut values: Vec<String> = (0..100).map(|at| format!("value-number-{at}")).collect();
        values.extend(["abababab".into(), "ab".into(), "babab-and-more".into()]);
        for value in &values {
            masker.register(value);
        }
        let text = "abababababab ab-c ab value-number-42 value-number-4 ababab-and-more";
        masker.inner.write().index_values();
        assert!(masker.inner.read().index.is_some());
        let joined = super::joined;
        let each = values.iter().flat_map(|v| super::places_of(text, v, false));
        let all = masker.inner.read().places_of_all(text);
        assert_eq!(joined(all), joined(each.collect()));
    }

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

    /// Every process gives a registered secret the same token, but none gives out a revoked one again.
    #[test]
    fn a_revoked_secret_that_is_registered_again_gets_another_token() {
        let secret = "registered-value-0123456789";
        let (masker, later) = (SecretMasker::default(), SecretMasker::default());
        let first = masker.register(secret);
        assert_ne!(later.register(secret), first);
        assert!(masker.revoke_token(&first));
        let second = masker.register(secret);
        assert_ne!(second, first);
        let read = |token: &str| masker.unmask_str_with_policy(token, "agent", "shell", None);
        assert_eq!(read(&first), first);
        assert_eq!(read(&second), secret);
    }

    #[test]
    fn verifiers_give_a_secret_back_to_another_masker_that_has_it() {
        use crate::masking::SecretVerifiers;
        use std::collections::BTreeMap;

        let secret = "registered-value-0123456789";
        let first = SecretMasker::new(vec![secret.into(), "another-value-0123456789".into()]);
        let second = SecretMasker::new(vec!["another-value-0123456789".into(), secret.into()]);
        let (old, new) = (first.register(secret), second.register(secret));
        assert_ne!(old, new);
        let written = serde_json::json!({ "key": [format!("k={old}")], old.clone(): 1 });
        let none = BTreeMap::new();
        let pause = || first.verifiers_for(&written, &none);
        let pauses = [pause(), pause()];
        let [one, two] = pauses.map(Option::unwrap);
        // salted for each pause, and holding no secret
        assert_ne!(one.by_token[&old], two.by_token[&old]);
        let stored = one.to_json().to_string();
        assert!(
            SecretVerifiers::from_json(&one.to_json()).is_some_and(|read| read.fits(
                &old,
                secret,
                &mut super::Hashes::new()
            ))
        );
        assert!(!stored.contains(secret) && !format!("{one:?}").contains(&one.salt));

        let by_token = BTreeMap::from([(old.clone(), vec![one, two])]);
        let (taken, names) = second.take_over(&written, &by_token).unwrap();
        let expected = serde_json::json!({ "key": [format!("k={new}")], new.clone(): 1 });
        assert_eq!(taken, expected);
        let without = SecretMasker::new(vec!["another-value-0123456789".into()]);
        assert_eq!(without.take_over(&written, &by_token), Err(old.clone()));
        // a pause of the second masker keeps the placeholder that is stored, for the same secret
        let again = second.verifiers_for(&written, &names).unwrap();
        assert!(again.fits(&old, secret, &mut super::Hashes::new()));
        let unknown = serde_json::json!("[SECRET:nobody]");
        assert!(first.verifiers_for(&unknown, &none).is_none());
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

#[cfg(test)]
#[path = "masking_bounds_tests.rs"]
mod bounds_tests;

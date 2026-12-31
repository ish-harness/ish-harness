use super::ModelError;
use base64::Engine as _;
use ish_data_plane::masking::replace_secret;
use ish_data_plane::redact::MIN_KNOWN;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// TCP connect timeout of a provider request when none is requested.
pub const DEFAULT_CONNECT_TIMEOUT_SECONDS: f64 = 30.0;
/// Longest wait for a response's headers when none is requested (5 minutes).
pub const DEFAULT_HEADERS_TIMEOUT_SECONDS: f64 = 300.0;
/// Longest wait between two chunks of a streamed reply when none is requested (30 minutes).
pub const DEFAULT_IDLE_TIMEOUT_SECONDS: f64 = 1_800.0;
/// First retry delay (doubled per attempt) when the provider sends no `Retry-After`.
pub const DEFAULT_RETRY_BACKOFF_BASE_SECONDS: f64 = 1.0;
/// Longest delay between two provider request attempts, unless a `Retry-After` asks for more.
pub const DEFAULT_RETRY_BACKOFF_MAX_SECONDS: f64 = 60.0;
/// Longest wait a provider may ask for with `Retry-After` of a model call that has no deadline.
pub(crate) const MAX_RETRY_AFTER_SECONDS: f64 = 600.0;
/// Retries after the first attempt of a model call when none are requested.
pub const DEFAULT_RETRY_ATTEMPTS: u32 = 5;
/// Backoff delays get up to this fraction added as jitter.
pub const RETRY_JITTER_FRACTION: f64 = 0.25;
/// Longest server-sent-events line a streaming provider response may carry.
pub const DEFAULT_SSE_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Most bytes of an error reply read from a provider (the rest is not read).
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Most bytes of a provider's error reply repeated in an error message.
pub(crate) const MAX_ERROR_TEXT_BYTES: usize = 4 * 1024;
/// Most bytes of a successful `model.decide` reply.
pub(crate) const MAX_DECISION_REPLY_BYTES: usize = 4 * 1024 * 1024;
/// Shared HTTP clients kept at once (one per connect timeout); the oldest is dropped first.
const MAX_SHARED_CLIENTS: usize = 16;
/// Connect timeouts are rounded to this step and kept within these bounds before a client is
/// chosen, so callers cannot create one client per arbitrary value.
const CONNECT_TIMEOUT_STEP_SECONDS: f64 = 0.1;
const CONNECT_TIMEOUT_MIN_SECONDS: f64 = 0.1;
const CONNECT_TIMEOUT_MAX_SECONDS: f64 = 600.0;
/// A configured number of seconds counts as a year at most: a larger one (any positive finite
/// number is accepted) could not be a `Duration` or be added to a point in time.
const MAX_CONFIGURED_SECONDS: f64 = 365.0 * 86_400.0;

/// The clock retries read: wall time for `Retry-After` dates, sleeping and the jitter source.
/// Tests inject one to assert delays without waiting.
pub trait RetryClock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> SystemTime;
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// A value in `[0, 1)`; the delay gets `jitter() * 25%` added.
    fn jitter(&self) -> f64;
}

#[derive(Debug)]
struct SystemClock;

impl RetryClock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn jitter(&self) -> f64 {
        (uuid::Uuid::new_v4().as_u128() % 1_000_000) as f64 / 1_000_000.0
    }
}

fn system_clock() -> Arc<dyn RetryClock> {
    static CLOCK: OnceLock<Arc<dyn RetryClock>> = OnceLock::new();
    CLOCK.get_or_init(|| Arc::new(SystemClock)).clone()
}

/// The shared clients, keyed by connect timeout in tenths of a second, oldest first.
#[derive(Default)]
struct SharedClients {
    clients: HashMap<u64, Client>,
    order: VecDeque<u64>,
}

fn shared_clients() -> &'static Mutex<SharedClients> {
    static CLIENTS: OnceLock<Mutex<SharedClients>> = OnceLock::new();
    CLIENTS.get_or_init(|| Mutex::new(SharedClients::default()))
}

/// The connect timeout a client is built with: rounded to 0.1 s and kept within 0.1–600 s (a
/// value that is not finite gets the default).
fn quantized_connect_timeout(seconds: f64) -> f64 {
    let seconds = if seconds.is_finite() {
        seconds
    } else {
        DEFAULT_CONNECT_TIMEOUT_SECONDS
    };
    let steps = (seconds / CONNECT_TIMEOUT_STEP_SECONDS).round();
    (steps * CONNECT_TIMEOUT_STEP_SECONDS)
        .clamp(CONNECT_TIMEOUT_MIN_SECONDS, CONNECT_TIMEOUT_MAX_SECONDS)
}

/// One shared HTTP client per connect timeout (a client holds the connection pool), at most 16 at
/// once: the timeout is rounded to 0.1 s within 0.1–600 s, and the oldest client is dropped when a
/// new one would exceed the bound (requests holding it keep it until they end).
/// It follows no redirect: every request it sends carries a provider credential (`Authorization`,
/// `x-api-key`, `x-goog-api-key` or a gateway's own header), and a redirect would take it to
/// another location. A redirect is answered with [`redirect_refusal`]'s error instead.
/// The error says why there is no client, and is a configuration error of the call: root
/// certificates none of which can be used, most often.
pub fn http_client_for(connect_timeout_seconds: f64) -> Result<Client, String> {
    let seconds = quantized_connect_timeout(connect_timeout_seconds);
    let key = (seconds / CONNECT_TIMEOUT_STEP_SECONDS).round() as u64;
    let mut shared = shared_clients()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(client) = shared.clients.get(&key) {
        return Ok(client.clone());
    }
    let client = client_builder()?
        .connect_timeout(Duration::from_secs_f64(seconds))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| {
            no_client(&transport_error_text(&error), &|name| {
                std::env::var_os(name)
            })
        })?;
    while shared.order.len() >= MAX_SHARED_CLIENTS {
        if let Some(oldest) = shared.order.pop_front() {
            shared.clients.remove(&oldest);
        }
    }
    shared.order.push_back(key);
    shared.clients.insert(key, client.clone());
    Ok(client)
}

/// What every HTTPS client of ish is built from: it also trusts the root certificates `SSL_CERT_FILE` and
/// `SSL_CERT_DIR` name. rustls and OpenSSL read the two variables themselves, in place of the system's roots. The
/// stacks of macOS and Windows do not, so there the named roots are added to the system's; every check stays.
/// The error says that the variables name certificates none of which can be used.
pub fn client_builder() -> Result<reqwest::ClientBuilder, String> {
    #[allow(unused_mut)]
    let mut builder = Client::builder();
    #[cfg(all(feature = "native-tls", any(windows, target_os = "macos")))]
    for root in added_roots(&|name| std::env::var_os(name))? {
        builder = builder.add_root_certificate(root);
    }
    Ok(builder)
}

/// The usable certificates of the files and folders [`ROOT_VARIABLES`] name, found by the reader the rustls builds
/// use. One that cannot be used is left out, as there, unless none can.
#[cfg(all(feature = "native-tls", any(windows, target_os = "macos")))]
fn added_roots(env: EnvOs<'_>) -> Result<Vec<reqwest::Certificate>, String> {
    let mut roots = Vec::new();
    let mut unusable = None;
    let mut read = |file: Option<&Path>, folder: Option<&Path>| {
        for der in rustls_native_certs::load_certs_from_paths(file, folder).certs {
            match reqwest::Certificate::from_der(&der) {
                Ok(root) => roots.push(root),
                Err(error) => unusable = Some(transport_error_text(&error)),
            }
        }
    };
    for (name, value) in named_roots(env) {
        match name {
            "SSL_CERT_DIR" => std::env::split_paths(&value)
                .filter(|folder| !folder.as_os_str().is_empty())
                .for_each(|folder| read(None, Some(&folder))),
            _ => read(Some(Path::new(&value)), None),
        }
    }
    match unusable {
        Some(error) if roots.is_empty() => Err(no_client(&error, env)),
        _ => Ok(roots),
    }
}

/// The variables that name root certificates to trust.
const ROOT_VARIABLES: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

type EnvOs<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The variables of [`ROOT_VARIABLES`] that are set, each with what it names.
fn named_roots(env: EnvOs<'_>) -> Vec<(&'static str, OsString)> {
    ROOT_VARIABLES
        .into_iter()
        .filter_map(|name| Some((name, env(name).filter(|value| !value.is_empty())?)))
        .collect()
}

fn no_client(error: &str, env: EnvOs<'_>) -> String {
    let named: Vec<String> = named_roots(env)
        .iter()
        .map(|(name, value)| format!("{name} ({})", value.to_string_lossy()))
        .collect();
    let from = match named.is_empty() {
        true => String::new(),
        false => format!(" with the root certificates of {}", named.join(" and ")),
    };
    format!("HTTPS cannot be set up{from}: {error}")
}

/// One line that says which of `SSL_CERT_FILE` and `SSL_CERT_DIR` gives no certificate (it cannot
/// be read, or holds none): the calls then trust the built-in roots alone (on macOS and
/// Windows the system's). `None` when there is nothing to say, and in a build that does not read them.
pub fn root_certificates_warning(env: EnvOs<'_>) -> Option<String> {
    // with both stacks compiled in, `native-tls` is the one used
    if cfg!(feature = "native-tls") {
        return cfg!(any(windows, target_os = "macos"))
            .then(|| without_certificates(env, "the system's"))
            .flatten();
    }
    cfg!(feature = "rustls-tls-native-roots")
        .then(|| without_certificates(env, "the built-in ones"))
        .flatten()
}

fn without_certificates(env: EnvOs<'_>, left: &str) -> Option<String> {
    let has_one = |path: &Path| {
        std::fs::read(path).is_ok_and(|text| {
            let mark = b"-----BEGIN CERTIFICATE-----";
            text.windows(mark.len()).any(|part| part == mark)
        })
    };
    let empty: Vec<String> = named_roots(env)
        .into_iter()
        .filter(|(name, value)| match *name {
            "SSL_CERT_DIR" => !std::env::split_paths(value)
                .filter_map(|folder| std::fs::read_dir(folder).ok())
                .flatten()
                .flatten()
                .any(|entry| entry.path().is_file() && has_one(&entry.path())),
            _ => !has_one(Path::new(value)),
        })
        .map(|(name, value)| format!("{name} ({})", value.to_string_lossy()))
        .collect();
    (!empty.is_empty()).then(|| {
        format!(
            "{} gives no root certificate: HTTPS trusts {left} only",
            empty.join(" and ")
        )
    })
}

/// How many shared clients are kept now.
#[cfg(test)]
pub(crate) fn shared_client_count() -> usize {
    shared_clients()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clients
        .len()
}

/// Read a reply body with no more than `idle` between two chunks, keeping at most `max` bytes.
/// Reading stops at the cap, at the idle limit or at a transport error; what arrived is kept.
/// The flag says whether the whole body was read.
pub(crate) async fn read_body_bounded(
    response: Response,
    max: usize,
    idle: Duration,
) -> (Vec<u8>, bool) {
    use futures::StreamExt;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout(idle, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                let room = max - body.len();
                if chunk.len() > room {
                    body.extend_from_slice(&chunk[..room]);
                    return (body, false);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return (body, true),
            Ok(Some(Err(_))) | Err(_) => return (body, false),
        }
    }
}

/// The words of a header name that say its value is a credential.
const CREDENTIAL_WORDS: [&str; 17] = [
    "auth",
    "authorization",
    "key",
    "apikey",
    "token",
    "secret",
    "cookie",
    "credential",
    "credentials",
    "password",
    "passwd",
    "pass",
    "pwd",
    "jwt",
    "sig",
    "signature",
    "session",
];

/// A caller header value this long is treated as a credential whatever its name says.
const OPAQUE_HEADER_VALUE: usize = 16;

pub use ish_data_plane::http_wire::holds_a_credential;

/// The credentials of a request as a reply could repeat them: the API key; the user name and password of the
/// base URL, as the `Basic` credential they are sent as and alone (a user name only without a
/// password); and the value of each caller
/// header whose name has one of [`CREDENTIAL_WORDS`] as a word or that is long, whole and without
/// a scheme word such as `Bearer`. What was given as a credential (the key, the URL's, a header that
/// [`holds_a_credential`]) is one however short it is; the value of another header is taken for one
/// from 8 characters on.
pub fn request_secrets(base_url: &str, api_key: &str, extra_headers: &HeaderMap) -> Vec<String> {
    request_secrets_with(base_url, api_key, extra_headers, &[])
}

/// Every text under `value` with the names that lead to it, joined as the words of a header name are.
fn named_texts<'a>(value: &'a Value, name: &str, out: &mut Vec<(String, &'a str)>) {
    let below = |key: &str| {
        if name.is_empty() {
            key.to_ascii_lowercase()
        } else {
            format!("{name}-{}", key.to_ascii_lowercase())
        }
    };
    match value {
        Value::String(text) => out.push((name.to_string(), text)),
        Value::Array(items) => items.iter().for_each(|item| named_texts(item, name, out)),
        Value::Object(members) => members
            .iter()
            .for_each(|(key, member)| named_texts(member, &below(key), out)),
        _ => {}
    }
}

/// [`request_secrets`] of a request whose body also holds `body_members` of the caller's: each of their texts is
/// taken as the value of a header named by the members that lead to it.
pub(crate) fn request_secrets_with(
    base_url: &str,
    api_key: &str,
    extra_headers: &HeaderMap,
    body_members: &[Option<&Value>],
) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let mut add = |value: &str, shortest: usize| {
        let value = value.trim();
        if value.len() >= shortest && !secrets.iter().any(|known| known == value) {
            secrets.push(value.to_string());
        }
    };
    add(api_key, 1);
    for segment in ish_data_plane::http_wire::url_path_credentials(base_url) {
        add(&segment, 1);
        add(&percent_decoded(&segment), 1);
    }
    if let Ok(url) = reqwest::Url::parse(base_url) {
        // a user name or a password travels as `Authorization: Basic`
        if !url.username().is_empty() || url.password().is_some() {
            let user = percent_decoded(url.username());
            let password = url.password().map(percent_decoded);
            let basic = format!("{user}:{}", password.as_deref().unwrap_or_default());
            add(&base64::engine::general_purpose::STANDARD.encode(basic), 1);
            match (url.password(), &password) {
                (Some(raw), Some(decoded)) => {
                    add(raw, 1);
                    add(decoded, 1);
                }
                // with no password the user name is the credential
                _ => {
                    add(url.username(), 1);
                    add(&user, 1);
                }
            }
        }
    }
    let mut values: Vec<(String, &str)> = extra_headers
        .iter()
        .filter_map(|(name, value)| Some((name.as_str().to_string(), value.to_str().ok()?)))
        .collect();
    for members in body_members.iter().flatten() {
        named_texts(members, "", &mut values);
    }
    for (name, value) in values {
        let named = name
            .split(['-', '_', '.'])
            .any(|word| CREDENTIAL_WORDS.contains(&word));
        let shortest = if holds_a_credential(&name) { 1 } else { 8 };
        if named {
            // one part of a cookie or of a `key=value` list can be echoed alone: its value,
            // not its name, with or without quotes
            for part in value.split([';', ',']) {
                let part = part.trim();
                let part = match part.split_once('=') {
                    // `=` that only pads a base64 value names nothing
                    Some((_, value)) if !value.trim_matches('=').is_empty() => value,
                    _ => part,
                };
                let part = part.trim().trim_matches('"');
                add(part, shortest);
                if let Some(last) = part.split_whitespace().last() {
                    add(last.trim_matches('"'), shortest);
                }
            }
        }
        if named || value.len() >= OPAQUE_HEADER_VALUE {
            // one of a list can be echoed alone
            if value.contains(',') {
                for item in value.split(',') {
                    add(item, 8);
                }
            }
            add(value, shortest);
            if let Some(last) = value.split_whitespace().last() {
                add(last, shortest);
            }
        }
    }
    // an echo can write a value as a JSON string writes it (some writers also escape `/` or
    // `+`) or percent-encoded, with hex digits of either case
    let escaped: Vec<String> = secrets
        .iter()
        .flat_map(|secret| {
            let quoted = serde_json::Value::from(secret.as_str()).to_string();
            let json = &quoted[1..quoted.len() - 1];
            [
                json.to_string(),
                secret.replace('/', "\\/"),
                json.replace('+', "\\u002B"),
                json.replace('+', "\\u002b"),
                percent_encoded(secret, |byte| format!("%{byte:02X}")),
                percent_encoded(secret, |byte| format!("%{byte:02x}")),
            ]
            .into_iter()
            .filter(move |form| form != secret)
        })
        .collect();
    secrets.extend(escaped);
    // the longest first: a secret that holds another is replaced whole
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
}

fn percent_encoded(text: &str, escape: impl Fn(u8) -> String) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                escape(byte)
            }
        })
        .collect()
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                at += 3;
            }
            None => {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// `text` with every one of `secrets` replaced by `[redacted]`. A server, or a proxy in front of
/// it, can repeat the request's credential in its reply (an "invalid key" message, an echo of the
/// request headers), and that reply's text goes into the error.
pub(crate) fn without_secrets(mut text: String, secrets: &[String]) -> String {
    for secret in secrets {
        if let Cow::Owned(replaced) = replace_secret(&text, secret, "[redacted]") {
            text = replaced;
        }
    }
    text
}

/// `text`, which was cut at its end, without a beginning of a secret (4 characters or more) the
/// cut may have left there.
fn without_cut_secret(mut text: String, secrets: &[String]) -> String {
    let longest = secrets
        .iter()
        .flat_map(|secret| {
            (4..secret.len())
                .rev()
                .filter_map(|length| secret.get(..length))
                // the start of a short one in the middle of a word is that word
                .find(|start| {
                    text.ends_with(start)
                        && (secret.len() >= MIN_KNOWN
                            || !text[..text.len() - start.len()]
                                .ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '-'))
                })
        })
        .map(str::len)
        .max();
    if let Some(length) = longest {
        text.truncate(text.len() - length);
        text.push_str("[redacted]");
    }
    text
}

/// An error reply's whole text as ish holds it: lossy UTF-8 without the request's credentials.
/// `complete` is false when the read was cut short.
pub(crate) fn error_body(body: &[u8], complete: bool, secrets: &[String]) -> String {
    let text = String::from_utf8_lossy(body)
        .trim_end_matches('\u{fffd}')
        .to_string();
    let text = without_secrets(text, secrets);
    if complete {
        text
    } else {
        without_cut_secret(text, secrets)
    }
}

/// An error reply's text as an error message repeats it: [`error_body`], at most 4 KiB, with a
/// note when it was cut (here or when it was read). The credentials go before the cut does.
pub(crate) fn error_text(body: &[u8], complete: bool, secrets: &[String]) -> String {
    let mut text = error_body(body, complete, secrets);
    let cut = text.len() > MAX_ERROR_TEXT_BYTES;
    if cut {
        let mut end = MAX_ERROR_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text = without_cut_secret(text, secrets);
    }
    if cut || !complete {
        text.push_str(" [truncated]");
    }
    text
}

/// Request headers a caller's `extra_headers` cannot set: the message framing and the connection,
/// which the HTTP client owns.
const FRAMING_HEADERS: [&str; 7] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "upgrade",
];

/// Request headers that carry the provider credential in one of the protocols. A caller's
/// `extra_headers` cannot set them for any provider: the credential comes from the API key alone.
const CREDENTIAL_HEADERS: [&str; 3] = ["authorization", "x-api-key", "x-goog-api-key"];

/// The headers of a provider request: the caller's `extra_headers`, then ish's own (credential,
/// API version, content type), which replace a caller header of the same name.
pub(crate) fn request_headers(extra: &HeaderMap, own: HeaderMap) -> HeaderMap {
    let mut headers = extra.clone();
    for (name, value) in own.iter() {
        headers.insert(name.clone(), value.clone());
    }
    headers
}

pub fn shared_http_client() -> Result<Client, String> {
    http_client_for(DEFAULT_CONNECT_TIMEOUT_SECONDS)
}

/// Provider transport settings of one model configuration. `None` keeps the Rust default.
#[derive(Clone, Default)]
pub struct TransportOptions {
    /// TCP connect timeout, in seconds.
    pub connect_timeout: Option<f64>,
    /// Longest wait for a response's headers, in seconds.
    pub headers_timeout: Option<f64>,
    /// Longest wait between two chunks of a streamed reply, in seconds.
    pub idle_timeout: Option<f64>,
    /// First retry delay, in seconds, doubled per attempt.
    pub retry_backoff_base: Option<f64>,
    /// Longest retry delay, in seconds, when the provider does not ask for more. A model call waits
    /// as long as `Retry-After` asks: up to 600 s, or with a `timeout` as long as that leaves time.
    pub retry_backoff_max: Option<f64>,
    /// Longest server-sent-events line, in bytes.
    pub sse_max_line_bytes: Option<usize>,
    /// Clock for retry sleeps, `Retry-After` dates and jitter; the system clock when `None`.
    pub clock: Option<Arc<dyn RetryClock>>,
}

impl std::fmt::Debug for TransportOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransportOptions")
            .field("connect_timeout", &self.connect_timeout)
            .field("headers_timeout", &self.headers_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("retry_backoff_base", &self.retry_backoff_base)
            .field("retry_backoff_max", &self.retry_backoff_max)
            .field("sse_max_line_bytes", &self.sse_max_line_bytes)
            .field("clock", &self.clock.is_some())
            .finish()
    }
}

impl PartialEq for TransportOptions {
    fn eq(&self, other: &Self) -> bool {
        self.connect_timeout == other.connect_timeout
            && self.headers_timeout == other.headers_timeout
            && self.idle_timeout == other.idle_timeout
            && self.retry_backoff_base == other.retry_backoff_base
            && self.retry_backoff_max == other.retry_backoff_max
            && self.sse_max_line_bytes == other.sse_max_line_bytes
            && self.clock.is_some() == other.clock.is_some()
    }
}

impl TransportOptions {
    /// Read and validate the transport fields of a model configuration object.
    pub fn from_config(config: &Value) -> Result<Self, String> {
        let seconds = |field: &str| -> Result<Option<f64>, String> {
            match config.get(field).filter(|value| !value.is_null()) {
                None => Ok(None),
                Some(value) => value
                    .as_f64()
                    .filter(|number| number.is_finite() && *number > 0.0)
                    .map(Some)
                    .ok_or_else(|| {
                        format!("ModelConfigurationError: {field} must be a positive finite number")
                    }),
            }
        };
        let sse_max_line_bytes = match config
            .get("sse_max_line_bytes")
            .filter(|value| !value.is_null())
        {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|number| *number > 0)
                    .and_then(|number| usize::try_from(number).ok())
                    .ok_or_else(|| {
                        "ModelConfigurationError: sse_max_line_bytes must be a positive integer"
                            .to_string()
                    })?,
            ),
        };
        Ok(Self {
            connect_timeout: seconds("connect_timeout")?,
            headers_timeout: seconds("headers_timeout")?,
            idle_timeout: seconds("idle_timeout")?,
            retry_backoff_base: seconds("retry_backoff_base")?,
            retry_backoff_max: seconds("retry_backoff_max")?,
            sse_max_line_bytes,
            clock: None,
        })
    }

    pub fn with_clock(mut self, clock: Arc<dyn RetryClock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn connect_timeout(&self) -> f64 {
        self.connect_timeout
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECONDS)
    }

    pub fn headers_timeout(&self) -> Duration {
        Duration::from_secs_f64(
            self.headers_timeout
                .unwrap_or(DEFAULT_HEADERS_TIMEOUT_SECONDS)
                .min(MAX_CONFIGURED_SECONDS),
        )
    }

    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs_f64(
            self.idle_timeout
                .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECONDS)
                .min(MAX_CONFIGURED_SECONDS),
        )
    }

    pub fn backoff_base(&self) -> f64 {
        self.retry_backoff_base
            .unwrap_or(DEFAULT_RETRY_BACKOFF_BASE_SECONDS)
            .min(MAX_CONFIGURED_SECONDS)
    }

    pub fn backoff_max(&self) -> f64 {
        self.retry_backoff_max
            .unwrap_or(DEFAULT_RETRY_BACKOFF_MAX_SECONDS)
            .min(MAX_CONFIGURED_SECONDS)
    }

    pub fn sse_max_line_bytes(&self) -> usize {
        self.sse_max_line_bytes
            .unwrap_or(DEFAULT_SSE_MAX_LINE_BYTES)
    }

    pub(crate) fn clock(&self) -> Arc<dyn RetryClock> {
        self.clock.clone().unwrap_or_else(system_clock)
    }

    /// The HTTP client for these settings: the shared client of this connect timeout.
    pub fn client(&self) -> Result<Client, String> {
        http_client_for(self.connect_timeout())
    }
}

/// A caller's `extra_headers`. Refused with a configuration error: `Host` and the other framing
/// headers, every `Proxy-*` header, and the credential headers `Authorization`, `x-api-key` and
/// `x-goog-api-key`, whatever the provider.
pub fn parse_gateway_headers(value: Option<&Value>) -> Result<HeaderMap, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(HeaderMap::new());
    };
    let object = value.as_object().ok_or_else(|| {
        "ModelConfigurationError: extra_headers must be a JSON object of string values".to_string()
    })?;
    let mut headers = HeaderMap::new();
    for (name, value) in object {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            format!("ModelConfigurationError: invalid extra header name '{name}': {error}")
        })?;
        let lower = header_name.as_str();
        if FRAMING_HEADERS.contains(&lower) || lower.starts_with("proxy-") {
            return Err(format!(
                "ModelConfigurationError: extra header '{name}' is set by the HTTP client and cannot be overridden"
            ));
        }
        if CREDENTIAL_HEADERS.contains(&lower) {
            return Err(format!(
                "ModelConfigurationError: extra header '{name}' carries the provider credential, which is set from the API key and cannot be set or overridden"
            ));
        }
        let header_value = value.as_str().ok_or_else(|| {
            format!("ModelConfigurationError: extra header '{name}' must have a string value")
        })?;
        let header_value = HeaderValue::from_str(header_value).map_err(|error| {
            format!("ModelConfigurationError: invalid value for extra header '{name}': {error}")
        })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

/// The statuses a model call retries: 429 and every 5xx (599 included) but 501 and 505, with which
/// a server says it will not serve the request at all.
pub fn is_retryable_status(status: u16) -> bool {
    status == 429 || ((500..=599).contains(&status) && !matches!(status, 501 | 505))
}

/// A `Retry-After` header value in seconds: delta-seconds, or an HTTP date relative to `now`.
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<f64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.0).then_some(seconds);
    }
    let when = httpdate::parse_http_date(value).ok()?;
    let seconds = when.duration_since(now).ok()?.as_secs_f64();
    (seconds > 0.0).then_some(seconds)
}

/// When the next attempt may start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum RetryDelay {
    /// After this many seconds.
    After(f64),
    /// Not within the backoff maximum: the provider's `Retry-After` asks for longer (`asked`), so
    /// a retry before then would be refused again. A model call waits `delay` (what was asked plus
    /// jitter): with a deadline when that leaves the time, without one when no more than
    /// [`MAX_RETRY_AFTER_SECONDS`] were asked. A call that reports no events ends.
    TooLong { asked: f64, delay: f64 },
}

/// The delay before retry number `attempt` (0 for the first retry): a `Retry-After` plus up to 25%
/// jitter (never earlier than asked, and never past the maximum; one above the maximum is
/// [`RetryDelay::TooLong`], with its own jitter), else base × 2^attempt plus up to 25% jitter,
/// capped at the maximum.
pub(crate) fn retry_delay_seconds(
    retry_after: Option<&str>,
    attempt: u32,
    options: &TransportOptions,
) -> RetryDelay {
    let clock = options.clock();
    let max = options.backoff_max();
    let jitter = 1.0 + RETRY_JITTER_FRACTION * clock.jitter().clamp(0.0, 1.0);
    if let Some(seconds) = retry_after.and_then(|value| parse_retry_after(value, clock.now())) {
        if seconds > max {
            return RetryDelay::TooLong {
                asked: seconds,
                delay: seconds * jitter,
            };
        }
        return RetryDelay::After((seconds * jitter).min(max));
    }
    let backoff = options.backoff_base() * 2_f64.powi(attempt.min(30) as i32);
    RetryDelay::After((backoff * jitter).clamp(0.0, max))
}

impl RetryDelay {
    /// The delay of a retry with no `Retry-After`, which is never too long.
    fn seconds(self) -> f64 {
        match self {
            RetryDelay::After(seconds) | RetryDelay::TooLong { delay: seconds, .. } => seconds,
        }
    }
}

pub(crate) use ish_data_plane::http_wire::redact_url;

/// The text of a reqwest error and its causes (refused connection, DNS, TLS) with its URL's
/// query and userinfo removed (reqwest prints the full URL).
pub(crate) fn transport_error_text(error: &reqwest::Error) -> String {
    ish_data_plane::http_wire::redact_error_text(
        &ish_data_plane::http_wire::error_chain_text(error),
        error.url().map(reqwest::Url::as_str),
    )
}

/// The error for a provider response that is a redirect (the shared clients follow none), naming
/// its status and target host; `None` for any other response.
pub(crate) fn redirect_refusal(response: &Response) -> Option<ModelError> {
    let status = response.status();
    if !status.is_redirection() {
        return None;
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok());
    Some(ModelError::ProviderResponse {
        status: Some(status.as_u16()),
        message: ish_data_plane::http_wire::redirect_refused(
            status.as_u16(),
            response.url().as_str(),
            location,
        ),
        retry_after_seconds: None,
    })
}

/// Send a request, retrying 429, 5xx and connection failures with backoff. A headers timeout is
/// final: the server may still be working on the abandoned request and bill it.
/// A redirect is not followed and not retried: it fails with [`redirect_refusal`]'s error.
pub(super) async fn send_with_retries(
    request: RequestBuilder,
    max_retries: u32,
    options: &TransportOptions,
) -> Result<Response, ModelError> {
    let clock = options.clock();
    let mut attempt = 0_u32;
    loop {
        let retry = request
            .try_clone()
            .ok_or_else(|| "HTTP request body cannot be retried".to_string())?;
        let sent = tokio::time::timeout(options.headers_timeout(), retry.send()).await;
        match sent {
            Ok(Ok(response)) => {
                if let Some(error) = redirect_refusal(&response) {
                    return Err(error);
                }
                let status = response.status();
                if !is_retryable_status(status.as_u16()) || attempt >= max_retries {
                    return Ok(response);
                }
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok());
                let RetryDelay::After(delay) = retry_delay_seconds(retry_after, attempt, options)
                else {
                    // the provider asks for a longer wait than retries allow: its reply is the answer
                    return Ok(response);
                };
                attempt += 1;
                clock.sleep(Duration::from_secs_f64(delay)).await;
            }
            Ok(Err(error)) => {
                // a request that ran out its own deadline (not a connect timeout) is not repeated
                let deadline = error.is_timeout() && !error.is_connect();
                if attempt >= max_retries || deadline {
                    return Err(ModelError::RequestTransport(transport_error_text(&error)));
                }
                let delay = retry_delay_seconds(None, attempt, options).seconds();
                attempt += 1;
                clock.sleep(Duration::from_secs_f64(delay)).await;
            }
            Err(_) => {
                return Err(ModelError::RequestTransport(format!(
                    "no response headers within {:.1} s",
                    options.headers_timeout().as_secs_f64()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_credential_in_the_path_or_in_a_header_list_is_a_secret_of_its_own() {
        let mut headers = super::HeaderMap::new();
        headers.insert(
            "x-forwarded-thing",
            "part-one-0123, part-two-4567".parse().unwrap(),
        );
        headers.insert("x-api-key", "key-one-0123,key-two-4567".parse().unwrap());
        let url = "https://host/s/9f8a7b6c5d4e3f2a1b0c9d8e/v1";
        let secrets = super::request_secrets(url, "", &headers);
        for one in [
            "9f8a7b6c5d4e3f2a1b0c9d8e",
            "part-one-0123",
            "part-two-4567",
            "key-two-4567",
        ] {
            assert!(secrets.iter().any(|held| held == one), "{one}: {secrets:?}");
        }
        assert!(!super::redact_url(url).contains("9f8a7b6c"));
    }

    #[test]
    fn a_configured_credential_is_a_secret_however_short() {
        let mut headers = super::HeaderMap::new();
        headers.insert("authorization", "Token h4".parse().unwrap());
        headers.insert("x-session-affinity", "true".parse().unwrap());
        let secrets = super::request_secrets("https://u9@host/v1", "q7z4m2", &headers);
        for one in ["q7z4m2", "u9", "Token h4", "h4"] {
            assert!(secrets.iter().any(|held| held == one), "{one}: {secrets:?}");
        }
        assert!(!secrets.iter().any(|held| held == "true"), "{secrets:?}");
        let password = super::request_secrets("https://u:p9@host/v1", "", &super::HeaderMap::new());
        assert!(password.iter().any(|held| held == "p9"), "{password:?}");
    }

    use super::*;
    use std::path::PathBuf;

    #[test]
    fn huge_configured_seconds_are_durations_that_fit_a_deadline() {
        let options = TransportOptions::from_config(&serde_json::json!({
            "headers_timeout": 1e300,
            "idle_timeout": f64::MAX,
            "retry_backoff_base": 1e300,
            "retry_backoff_max": 1e300,
        }))
        .unwrap();
        let year = Duration::from_secs(365 * 86_400);
        assert_eq!(options.headers_timeout(), year);
        assert_eq!(options.idle_timeout(), year);
        let delay = retry_delay_seconds(None, 30, &options).seconds();
        let delay = Duration::from_secs_f64(delay);
        assert!(delay <= year, "{delay:?}");
        assert!(std::time::Instant::now().checked_add(delay).is_some());
    }

    #[test]
    fn a_named_place_without_a_root_certificate_is_told() {
        let folder = tempfile::tempdir().unwrap();
        let path = |name: &str| folder.path().join(name);
        let pem = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        std::fs::write(path("empty.pem"), "nothing\n").unwrap();
        for (name, held) in [("full", pem), ("none", "nothing\n")] {
            std::fs::create_dir(path(name)).unwrap();
            std::fs::write(path(name).join("one.0"), held).unwrap();
        }
        let told = |file: Option<PathBuf>, dir: Option<PathBuf>| {
            without_certificates(
                &|name| {
                    let set = if name == "SSL_CERT_FILE" { &file } else { &dir };
                    set.clone().map(Into::into)
                },
                "the system's",
            )
        };
        assert_eq!(told(None, None), None);
        assert_eq!(told(Some(path("full/one.0")), Some(path("full"))), None);
        for file in ["empty.pem", "missing.pem"] {
            let text = told(Some(path(file)), Some(path("full"))).unwrap();
            assert!(
                text.starts_with("SSL_CERT_FILE") && text.contains(file),
                "{text}"
            );
            assert!(
                !text.contains("SSL_CERT_DIR") && !text.contains('\n'),
                "{text}"
            );
        }
        for dir in ["none", "missing"] {
            let text = told(None, Some(path(dir))).unwrap();
            assert!(text.starts_with("SSL_CERT_DIR"), "{text}");
        }
    }

    /// macOS and Windows read neither variable themselves: what they name is read here.
    #[cfg(all(feature = "native-tls", any(windows, target_os = "macos")))]
    #[test]
    fn the_named_roots_are_added_where_the_system_does_not_read_them() {
        // a self-signed certificate whose key is gone
        const ROOT: &str = "\
-----BEGIN CERTIFICATE-----
MIIBZjCCAQygAwIBAgIUBzRaJs4oxx1QXLm02rqnqCpY1Y8wCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNaXNoIHRlc3Qgcm9vdDAgFw0yNjEyMjMyMzIzNTJaGA8yMTI2
MTEyOTIzMjM1MlowGDEWMBQGA1UEAwwNaXNoIHRlc3Qgcm9vdDBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABCMLNLXpKrccFetYfzejMtKv76KtAkwFKivS+uQgObXt
zfq0hdUNckHN/2xsM0WyT4qPl5srquLB31xK4kTLTBGjMjAwMB0GA1UdDgQWBBSp
e50h3XSNDr7l3jq7RyUkYAWcsDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMC
A0gAMEUCIQCYvTQYtOSeGygzBXcrPFPaTevW5Fp+pC7zywF5X92MMAIgAgBF1SkH
IM6UxT4p2hYfGzbSNvLtlRf7Ou7ZpFHlLYo=
-----END CERTIFICATE-----
";
        const BROKEN: &str =
            "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n";
        let folder = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = folder.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        };
        let root = write("roots/0a1b2c3d.0", ROOT);
        let broken = write("broken.pem", BROKEN);
        let both = write("both.pem", &format!("{BROKEN}{ROOT}"));
        let count = |variable: &str, value: OsString| {
            added_roots(&|name| (name == variable).then(|| value.clone())).map(|roots| roots.len())
        };
        assert_eq!(count("OTHER", "x".into()), Ok(0));
        assert_eq!(count("SSL_CERT_FILE", root.clone().into()), Ok(1));
        assert_eq!(count("SSL_CERT_FILE", both.into()), Ok(1));
        let missing = folder.path().join("missing");
        assert_eq!(count("SSL_CERT_FILE", missing.clone().into()), Ok(0));
        let folders = [missing, root.parent().unwrap().to_path_buf()];
        let folders = std::env::join_paths(folders).unwrap();
        assert_eq!(count("SSL_CERT_DIR", folders), Ok(1));
        let error = count("SSL_CERT_FILE", broken.into()).unwrap_err();
        assert!(
            error.contains("SSL_CERT_FILE") && error.contains("broken.pem"),
            "{error}"
        );
    }

    #[test]
    fn a_client_that_cannot_be_built_is_told_with_the_roots_it_was_given() {
        let failure = "zero valid certificates";
        let named = no_client(failure, &|name| {
            (name == "SSL_CERT_FILE").then(|| "/etc/own.pem".into())
        });
        assert!(named.contains("SSL_CERT_FILE (/etc/own.pem)"), "{named}");
        assert!(
            named.contains(failure) && !named.contains("SSL_CERT_DIR"),
            "{named}"
        );
        let plain = no_client(failure, &|_| None);
        assert!(
            plain.contains(failure) && !plain.contains("SSL_CERT"),
            "{plain}"
        );
    }

    #[test]
    fn many_connect_timeouts_keep_a_bounded_number_of_clients() {
        // values a caller could send, including ones a client cannot be built with
        for index in 0..20 {
            http_client_for(0.05 + index as f64 * 1.7).unwrap();
        }
        for value in [f64::MAX, 1e300, -5.0, 0.0, f64::NAN, f64::INFINITY] {
            http_client_for(value).unwrap();
        }
        assert!(shared_client_count() <= MAX_SHARED_CLIENTS);
        // nearby values share one client
        assert_eq!(
            quantized_connect_timeout(2.04),
            quantized_connect_timeout(1.96)
        );
        assert_eq!(
            quantized_connect_timeout(1e300),
            CONNECT_TIMEOUT_MAX_SECONDS
        );
        assert_eq!(quantized_connect_timeout(-1.0), CONNECT_TIMEOUT_MIN_SECONDS);
    }

    #[test]
    fn a_short_key_leaves_the_words_of_a_reply_that_hold_it() {
        let secrets = super::request_secrets("https://host/v1", "x", &super::HeaderMap::new());
        let reply = "model 'x-large' not found, the next one: x".to_string();
        assert_eq!(
            super::without_secrets(reply, &secrets),
            "model 'x-large' not found, the next one: [redacted]"
        );
        let secrets = super::request_secrets("https://host/v1", "none", &super::HeaderMap::new());
        let cut = "nonexistent, then non".to_string();
        assert_eq!(super::without_cut_secret(cut.clone(), &secrets), cut);
    }
}

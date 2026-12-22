use super::ModelError;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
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
/// Longest delay between two provider request attempts, and the cap of a `Retry-After`.
pub const DEFAULT_RETRY_BACKOFF_MAX_SECONDS: f64 = 60.0;
/// Retries after the first attempt of a model call when none are requested.
pub const DEFAULT_RETRY_ATTEMPTS: u32 = 5;
/// Backoff delays get up to this fraction added as jitter.
pub const RETRY_JITTER_FRACTION: f64 = 0.25;
/// Longest server-sent-events line a streaming provider response may carry.
pub const DEFAULT_SSE_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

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

/// One shared HTTP client per distinct connect timeout (a client holds the connection pool).
/// It follows no redirect: every request it sends carries a provider credential (`Authorization`,
/// `x-api-key`, `x-goog-api-key` or a gateway's own header), and a redirect would take it to
/// another location. A redirect is answered with [`redirect_refusal`]'s error instead.
pub fn http_client_for(connect_timeout_seconds: f64) -> Client {
    static CLIENTS: OnceLock<Mutex<HashMap<u64, Client>>> = OnceLock::new();
    let clients = CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut clients = clients
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clients
        .entry(connect_timeout_seconds.to_bits())
        .or_insert_with(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs_f64(connect_timeout_seconds))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("valid shared HTTP client configuration")
        })
        .clone()
}

pub fn shared_http_client() -> Client {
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
    /// Longest retry delay (and `Retry-After`), in seconds.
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
                .unwrap_or(DEFAULT_HEADERS_TIMEOUT_SECONDS),
        )
    }

    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs_f64(self.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT_SECONDS))
    }

    pub fn backoff_base(&self) -> f64 {
        self.retry_backoff_base
            .unwrap_or(DEFAULT_RETRY_BACKOFF_BASE_SECONDS)
    }

    pub fn backoff_max(&self) -> f64 {
        self.retry_backoff_max
            .unwrap_or(DEFAULT_RETRY_BACKOFF_MAX_SECONDS)
    }

    pub fn sse_max_line_bytes(&self) -> usize {
        self.sse_max_line_bytes
            .unwrap_or(DEFAULT_SSE_MAX_LINE_BYTES)
    }

    pub(crate) fn clock(&self) -> Arc<dyn RetryClock> {
        self.clock.clone().unwrap_or_else(system_clock)
    }

    /// The HTTP client for these settings: the shared client of this connect timeout.
    pub fn client(&self) -> Client {
        http_client_for(self.connect_timeout())
    }
}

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

/// The statuses a model call retries: 429 and every 5xx (599 included).
pub fn is_retryable_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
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

/// The delay before retry number `attempt` (0 for the first retry): a `Retry-After` capped at the
/// maximum, else base × 2^attempt plus up to 25% jitter.
pub(super) fn retry_delay_seconds(
    retry_after: Option<&str>,
    attempt: u32,
    options: &TransportOptions,
) -> f64 {
    let clock = options.clock();
    let max = options.backoff_max();
    if let Some(seconds) = retry_after.and_then(|value| parse_retry_after(value, clock.now())) {
        return seconds.min(max);
    }
    let backoff = options.backoff_base() * 2_f64.powi(attempt.min(30) as i32);
    let jittered = backoff * (1.0 + RETRY_JITTER_FRACTION * clock.jitter().clamp(0.0, 1.0));
    jittered.clamp(0.0, max)
}

pub(crate) use ish_data_plane::http_wire::redact_url;

/// The text of a reqwest error with its URL's query and userinfo removed (reqwest prints the
/// full URL).
pub(crate) fn transport_error_text(error: &reqwest::Error) -> String {
    ish_data_plane::http_wire::redact_error_text(
        &error.to_string(),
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
    })
}

/// Send a request, retrying 429, 5xx, connection failures and headers timeouts with backoff.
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
                let delay = retry_delay_seconds(retry_after, attempt, options);
                attempt += 1;
                clock.sleep(Duration::from_secs_f64(delay)).await;
            }
            Ok(Err(error)) => {
                if attempt >= max_retries {
                    return Err(ModelError::RequestTransport(transport_error_text(&error)));
                }
                let delay = retry_delay_seconds(None, attempt, options);
                attempt += 1;
                clock.sleep(Duration::from_secs_f64(delay)).await;
            }
            Err(_) => {
                if attempt >= max_retries {
                    return Err(ModelError::RequestTransport(format!(
                        "no response headers within {:.0} s",
                        options.headers_timeout().as_secs_f64()
                    )));
                }
                let delay = retry_delay_seconds(None, attempt, options);
                attempt += 1;
                clock.sleep(Duration::from_secs_f64(delay)).await;
            }
        }
    }
}

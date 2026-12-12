use super::ModelError;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

/// TCP connect timeout of a provider request when none is requested.
pub const DEFAULT_CONNECT_TIMEOUT_SECONDS: f64 = 15.0;
/// First retry delay (doubled per attempt) when the provider sends no `Retry-After`.
pub const DEFAULT_RETRY_BACKOFF_BASE_SECONDS: f64 = 0.5;
/// Longest delay between two provider request attempts.
pub const DEFAULT_RETRY_BACKOFF_MAX_SECONDS: f64 = 60.0;
/// Longest server-sent-events line a streaming provider response may carry.
pub const DEFAULT_SSE_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

pub fn shared_http_client() -> Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs_f64(DEFAULT_CONNECT_TIMEOUT_SECONDS))
                .build()
                .expect("valid shared HTTP client configuration")
        })
        .clone()
}

/// Provider transport settings of one model configuration. `None` keeps the Rust default.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportOptions {
    /// TCP connect timeout, in seconds.
    pub connect_timeout: Option<f64>,
    /// First retry delay, in seconds, doubled per attempt.
    pub retry_backoff_base: Option<f64>,
    /// Longest retry delay, in seconds.
    pub retry_backoff_max: Option<f64>,
    /// Longest server-sent-events line, in bytes.
    pub sse_max_line_bytes: Option<usize>,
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
            retry_backoff_base: seconds("retry_backoff_base")?,
            retry_backoff_max: seconds("retry_backoff_max")?,
            sse_max_line_bytes,
        })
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

    /// The HTTP client for these settings: the shared client unless a connect timeout is set.
    pub fn client(&self) -> Client {
        match self.connect_timeout {
            None => shared_http_client(),
            Some(seconds) => Client::builder()
                .connect_timeout(Duration::from_secs_f64(seconds))
                .build()
                .unwrap_or_else(|_| shared_http_client()),
        }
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

pub(super) fn retry_delay_seconds(
    retry_after: Option<&str>,
    attempt: u32,
    options: &TransportOptions,
) -> f64 {
    retry_after
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or_else(|| options.backoff_base() * 2_f64.powi(attempt as i32))
        .clamp(0.0, options.backoff_max())
}

pub(super) async fn send_with_retries(
    request: RequestBuilder,
    max_retries: u32,
    options: &TransportOptions,
) -> Result<Response, ModelError> {
    let mut attempt = 0_u32;
    loop {
        let retry = request
            .try_clone()
            .ok_or_else(|| "HTTP request body cannot be retried".to_string())?;
        match retry.send().await {
            Ok(response) => {
                let status = response.status();
                if !matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS
                        | StatusCode::INTERNAL_SERVER_ERROR
                        | StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                ) || attempt >= max_retries
                {
                    return Ok(response);
                }
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok());
                let delay = retry_delay_seconds(retry_after, attempt, options);
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            Err(error) if attempt < max_retries => {
                let delay = retry_delay_seconds(None, attempt, options);
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                let _ = error;
            }
            Err(error) => return Err(ModelError::RequestTransport(error.to_string())),
        }
    }
}

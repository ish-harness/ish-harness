use super::ModelError;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

pub fn shared_http_client() -> Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("valid shared HTTP client configuration")
        })
        .clone()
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

pub(super) fn retry_delay_seconds(retry_after: Option<&str>, attempt: u32) -> f64 {
    retry_after
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or_else(|| 0.5 * 2_f64.powi(attempt as i32))
        .clamp(0.0, 60.0)
}

pub(super) async fn send_with_retries(
    request: RequestBuilder,
    max_retries: u32,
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
                let delay = retry_delay_seconds(retry_after, attempt);
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            Err(error) if attempt < max_retries => {
                let delay = retry_delay_seconds(None, attempt);
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                let _ = error;
            }
            Err(error) => return Err(ModelError::RequestTransport(error.to_string())),
        }
    }
}

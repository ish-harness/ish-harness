use super::ModelError;
use reqwest::header::HeaderMap;
use serde_json::Value;

pub fn provider_reported_cost(
    body: Option<&Value>,
    headers: &HeaderMap,
) -> Result<Option<f64>, ModelError> {
    // the Responses protocol nests its `usage` in `response`
    let json_cost = body
        .and_then(|value| {
            ["/usage/cost", "/response/usage/cost"]
                .iter()
                .find_map(|pointer| value.pointer(pointer).filter(|value| !value.is_null()))
        })
        .map(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
                .ok_or_else(|| {
                    ModelError::InvalidProviderAccounting(
                        "usage.cost must be a finite non-negative number".into(),
                    )
                })
        })
        .transpose()?;
    let header_cost = headers
        .get("x-litellm-response-cost")
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .ok_or_else(|| {
                    ModelError::InvalidProviderAccounting(
                        "x-litellm-response-cost must be a finite non-negative number".into(),
                    )
                })
        })
        .transpose()?;
    for (source, cost) in [
        ("usage.cost", json_cost),
        ("x-litellm-response-cost", header_cost),
    ] {
        if cost.is_some_and(|cost| !cost.is_finite() || cost < 0.0) {
            return Err(ModelError::InvalidProviderAccounting(format!(
                "{source} must be a finite non-negative number"
            )));
        }
    }
    Ok(json_cost.or(header_cost))
}

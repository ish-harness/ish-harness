pub(crate) use ish_data_plane::protocols;

pub mod aggregate;
pub mod diff;
pub mod quality;

pub use aggregate::*;
pub use diff::*;
pub use quality::*;

/// Compare JSON values while treating an integral floating-point number and
/// its integer spelling as the same value. JavaScript JSON serialization
/// cannot preserve a numeric distinction such as `50.0` versus `50` after a
/// Rust response is parsed and sent back through the C ABI. Restrict that
/// equivalence to the exactly representable integer range of IEEE-754 f64 so
/// large integer changes remain detectable.
pub fn json_semantically_equal(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (left, right) {
        (Value::Number(a), Value::Number(b)) if a == b => true,
        (Value::Number(a), Value::Number(b)) => {
            const MAX_EXACT_F64_INTEGER: f64 = 9_007_199_254_740_991.0;
            let (integer, float) = if let (Some(integer), Some(float)) = (a.as_i64(), b.as_f64()) {
                (Some(integer as f64), Some(float))
            } else if let (Some(integer), Some(float)) = (a.as_u64(), b.as_f64()) {
                (Some(integer as f64), Some(float))
            } else if let (Some(float), Some(integer)) = (a.as_f64(), b.as_i64()) {
                (Some(integer as f64), Some(float))
            } else if let (Some(float), Some(integer)) = (a.as_f64(), b.as_u64()) {
                (Some(integer as f64), Some(float))
            } else {
                (None, None)
            };
            matches!((integer, float), (Some(integer), Some(float))
                if float.is_finite()
                    && float.fract() == 0.0
                    && float.abs() <= MAX_EXACT_F64_INTEGER
                    && integer == float)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_semantically_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| json_semantically_equal(value, other))
                })
        }
        _ => left == right,
    }
}

/// Normalize the host callback concurrency accepted by all SDK evaluators.
/// Missing values use the shared default (4); integers below one clamp to one.
pub fn normalize_suite_concurrency(value: Option<&serde_json::Value>) -> Result<usize, String> {
    let Some(value) = value else { return Ok(4) };
    if let Some(number) = value.as_i64() {
        return Ok(number.max(1) as usize);
    }
    if let Some(number) = value.as_u64() {
        return Ok(usize::try_from(number).unwrap_or(usize::MAX).max(1));
    }
    Err("concurrency must be an integer".into())
}

#[cfg(test)]
mod concurrency_tests {
    use super::{json_semantically_equal, normalize_suite_concurrency};
    use serde_json::json;

    #[test]
    fn suite_concurrency_defaults_clamps_and_rejects_non_integers() {
        assert_eq!(normalize_suite_concurrency(None).unwrap(), 4);
        assert!(normalize_suite_concurrency(Some(&json!(null))).is_err());
        assert_eq!(normalize_suite_concurrency(Some(&json!(-4))).unwrap(), 1);
        assert_eq!(normalize_suite_concurrency(Some(&json!(0))).unwrap(), 1);
        assert_eq!(normalize_suite_concurrency(Some(&json!(3))).unwrap(), 3);
        assert!(normalize_suite_concurrency(Some(&json!(1.5))).is_err());
        assert!(normalize_suite_concurrency(Some(&json!(true))).is_err());
    }

    #[test]
    fn json_semantic_comparison_accepts_integral_float_roundtrips_only() {
        assert!(json_semantically_equal(
            &json!({"rate": 50.0}),
            &json!({"rate": 50})
        ));
        assert!(json_semantically_equal(
            &json!([0.0, -2.0]),
            &json!([0, -2])
        ));
        assert!(!json_semantically_equal(
            &json!({"rate": 50.25}),
            &json!({"rate": 50})
        ));
        assert!(!json_semantically_equal(
            &json!(9_007_199_254_740_992.0),
            &json!(9_007_199_254_740_993_u64)
        ));
        assert!(!json_semantically_equal(
            &json!({"rate": 50.0}),
            &json!({"different": 50})
        ));
    }
}

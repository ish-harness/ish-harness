use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

pub const MAX_EVAL_ARTIFACT_JSON_BYTES: usize = 16 * 1024 * 1024;

/// Compare two Rust-generated evaluation artifacts and return a stable per-case
/// diff plus aggregate metric deltas.
///
/// Both inputs must be complete version-2 artifacts. Their source cases are
/// re-evaluated and the full result must match, which rejects altered reports,
/// missing fields, and stale digests before a comparison is produced.
pub fn diff_eval_artifacts(before: &Value, after: &Value) -> Result<Value, String> {
    let before_cases = validated_artifact_cases(before, "before")?;
    let after_cases = validated_artifact_cases(after, "after")?;

    let before_sources = source_cases_by_id(before, "before")?;
    let after_sources = source_cases_by_id(after, "after")?;

    let before_results = result_cases_by_id(before_cases, "before")?;
    let after_results = result_cases_by_id(after_cases, "after")?;

    let ids: std::collections::BTreeSet<&str> = before_results
        .keys()
        .chain(after_results.keys())
        .copied()
        .collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged = 0usize;

    for id in ids {
        match (before_results.get(id), after_results.get(id)) {
            (None, Some(after_result)) => added.push(json!({
                "id": id,
                "passed": passed(after_result),
                "result": after_result,
            })),
            (Some(before_result), None) => removed.push(json!({
                "id": id,
                "passed": passed(before_result),
                "result": before_result,
            })),
            (Some(before_result), Some(after_result)) => {
                let source_before = before_sources.get(id).ok_or_else(|| {
                    format!("Validated before artifact is missing source case '{id}'")
                })?;
                let source_after = after_sources.get(id).ok_or_else(|| {
                    format!("Validated after artifact is missing source case '{id}'")
                })?;
                let source_changed = source_before != source_after;
                let result_changed = before_result != after_result;
                if source_changed || result_changed {
                    changed.push(json!({
                        "id": id,
                        "source_changed": source_changed,
                        "result_changed": result_changed,
                        "passed_from": passed(before_result),
                        "passed_to": passed(after_result),
                        "result_before": before_result,
                        "result_after": after_result,
                    }));
                } else {
                    unchanged += 1;
                }
            }
            (None, None) => unreachable!("id is drawn from the union of case IDs"),
        }
    }

    let aggregate_before = before
        .get("aggregate")
        .and_then(Value::as_object)
        .ok_or_else(|| "Validated before artifact is missing aggregate".to_string())?;
    let aggregate_after = after
        .get("aggregate")
        .and_then(Value::as_object)
        .ok_or_else(|| "Validated after artifact is missing aggregate".to_string())?;

    let mut aggregate_delta = Map::new();
    for field in [
        "total",
        "passed",
        "failed",
        "accuracy_pct",
        "avg_duration_ms",
        "total_tokens",
        "total_cost_usd",
    ] {
        let left = aggregate_before
            .get(field)
            .and_then(as_f64)
            .ok_or_else(|| format!("Before artifact aggregate.{field} is not numeric"))?;
        let right = aggregate_after
            .get(field)
            .and_then(as_f64)
            .ok_or_else(|| format!("After artifact aggregate.{field} is not numeric"))?;
        let delta = right - left;
        let value = serde_json::Number::from_f64(delta)
            .ok_or_else(|| format!("Aggregate delta for {field} is not finite"))?;
        aggregate_delta.insert(field.to_string(), Value::Number(value));
    }

    Ok(json!({
        "diff_version": 1,
        "before_input_sha256": before["input_sha256"],
        "after_input_sha256": after["input_sha256"],
        "before_report_sha256": before["report_sha256"],
        "after_report_sha256": after["report_sha256"],
        "added": added,
        "removed": removed,
        "changed": changed,
        "unchanged": unchanged,
        "aggregate_delta": Value::Object(aggregate_delta),
    }))
}

fn validated_artifact_cases<'a>(artifact: &'a Value, label: &str) -> Result<&'a [Value], String> {
    if artifact.get("artifact_version").and_then(Value::as_u64) != Some(2) {
        return Err(format!("{label} evaluation artifact must be version 2"));
    }
    let source_cases = artifact
        .get("source_cases")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} evaluation artifact is missing source_cases"))?;
    let expected = crate::protocols::evaluate_case_suite(source_cases)?;
    if !crate::json_semantically_equal(&expected, artifact) {
        return Err(format!(
            "{label} evaluation artifact does not match source_cases or its report digest"
        ));
    }
    artifact
        .get("cases")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{label} evaluation artifact is missing cases"))
}

fn source_cases_by_id<'a>(
    artifact: &'a Value,
    label: &str,
) -> Result<BTreeMap<&'a str, &'a Value>, String> {
    let cases = artifact
        .get("source_cases")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} evaluation artifact is missing source_cases"))?;
    cases
        .iter()
        .map(|case| {
            let id = case
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{label} source case has no string id"))?;
            Ok((id, case))
        })
        .collect()
}

fn result_cases_by_id<'a>(
    cases: &'a [Value],
    label: &str,
) -> Result<BTreeMap<&'a str, &'a Value>, String> {
    cases
        .iter()
        .map(|case| {
            let id = case
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{label} evaluated case has no string id"))?;
            let result = case
                .get("result")
                .ok_or_else(|| format!("{label} evaluated case '{id}' has no result"))?;
            Ok((id, result))
        })
        .collect()
}

fn passed(result: &Value) -> Option<bool> {
    result.get("passed").and_then(Value::as_bool)
}

fn as_f64(value: &Value) -> Option<f64> {
    value.as_f64()
}

#[cfg(test)]
mod tests {
    use super::diff_eval_artifacts;
    use crate::protocols::evaluate_case_suite;
    use serde_json::{json, Value};

    fn artifact(cases: Vec<Value>) -> Value {
        evaluate_case_suite(&cases).unwrap()
    }

    fn source(id: &str, output: &str, expected: &str, duration: f64, tokens: u64) -> Value {
        json!({
            "id": id,
            "observed": {
                "content": output,
                "history": [],
                "duration_ms": duration,
                "total_tokens": tokens,
                "total_cost_usd": 0.001
            },
            "expected": {"expected_output_contains": expected}
        })
    }

    #[test]
    fn diff_reports_sorted_added_removed_changed_and_metric_deltas() {
        let before = artifact(vec![
            source("keep", "stable", "stable", 4.0, 10),
            source("change", "old", "old", 6.0, 20),
            source("remove", "gone", "gone", 10.0, 30),
        ]);
        let after = artifact(vec![
            source("change", "new", "new", 3.0, 12),
            source("keep", "stable", "stable", 4.0, 10),
            source("add", "new case", "new", 2.0, 5),
        ]);

        let diff = diff_eval_artifacts(&before, &after).unwrap();
        assert_eq!(diff["diff_version"], 1);
        assert_eq!(diff["added"][0]["id"], "add");
        assert_eq!(diff["removed"][0]["id"], "remove");
        assert_eq!(diff["changed"][0]["id"], "change");
        assert_eq!(diff["changed"][0]["passed_from"], true);
        assert_eq!(diff["changed"][0]["passed_to"], true);
        assert_eq!(diff["unchanged"], 1);
        assert_eq!(diff["aggregate_delta"]["total"], 0.0);
        assert_eq!(diff["aggregate_delta"]["passed"], 0.0);
        assert_eq!(diff["aggregate_delta"]["total_tokens"], -33.0);
    }

    #[test]
    fn diff_reports_pass_state_changes_and_is_deterministic() {
        let before = artifact(vec![source("case", "wrong", "expected", 1.0, 1)]);
        let after = artifact(vec![source("case", "expected answer", "expected", 2.0, 2)]);

        let first = diff_eval_artifacts(&before, &after).unwrap();
        let second = diff_eval_artifacts(&before, &after).unwrap();
        assert_eq!(first, second);
        assert_eq!(first["changed"][0]["passed_from"], false);
        assert_eq!(first["changed"][0]["passed_to"], true);
        assert_eq!(first["changed"][0]["result_changed"], true);
        assert_eq!(first["aggregate_delta"]["passed"], 1.0);
    }

    #[test]
    fn diff_rejects_unsupported_or_tampered_artifacts() {
        let valid = artifact(vec![source("case", "ok", "ok", 1.0, 1)]);
        let mut tampered = valid.clone();
        tampered["aggregate"]["passed"] = json!(0);
        assert!(diff_eval_artifacts(&valid, &tampered)
            .unwrap_err()
            .contains("does not match"));
        assert!(diff_eval_artifacts(&json!({"artifact_version": 1}), &valid)
            .unwrap_err()
            .contains("version 2"));
    }

    #[test]
    fn diff_accepts_safe_integer_float_roundtrip_and_still_rejects_tampering() {
        let valid = artifact(vec![source("same", "ok", "ok", 1.0, 1)]);
        let mut wire: Value =
            serde_json::from_str(&serde_json::to_string(&valid).unwrap()).unwrap();
        wire["aggregate"]["accuracy_pct"] = json!(100);
        assert!(diff_eval_artifacts(&wire, &wire).is_ok(), "{wire:#}");

        let mut tampered = wire.clone();
        tampered["aggregate"]["passed"] = json!(0);
        assert!(diff_eval_artifacts(&wire, &tampered)
            .unwrap_err()
            .contains("does not match"));
    }
}

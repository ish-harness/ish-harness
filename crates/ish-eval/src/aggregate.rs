//! Deterministic per-tag evaluation breakdowns for validated suite artifacts.
//!
//! Tags are descriptive case metadata. They do not affect case scoring; this
//! module reports metrics by slice so aggregate success cannot hide a failing
//! cohort. The source artifact is recomputed before its results are trusted.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const MAX_TAGS_PER_CASE: usize = 32;
const MAX_TAG_BYTES: usize = 128;

/// Build aggregate metrics for each tag in a versioned evaluation artifact.
///
/// A case can carry `tags: ["safety", "tool-use"]`. Each case is counted once
/// in each of its tags. Untagged cases remain in the overall artifact aggregate
/// and are intentionally omitted from tag groups.
pub fn aggregate_eval_artifact_by_tag(artifact: &Value) -> Result<Value, String> {
    if artifact.get("artifact_version").and_then(Value::as_u64) != Some(2) {
        return Err("Evaluation artifact must be version 2".into());
    }
    let source_cases = artifact
        .get("source_cases")
        .and_then(Value::as_array)
        .ok_or_else(|| "Evaluation artifact is missing source_cases".to_string())?;
    let expected = crate::protocols::evaluate_case_suite(source_cases)?;
    if !crate::json_semantically_equal(&expected, artifact) {
        return Err("Evaluation artifact does not match source_cases or its report digest".into());
    }
    let evaluated_cases = artifact["cases"]
        .as_array()
        .ok_or_else(|| "Evaluation artifact is missing cases".to_string())?;
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut group_case_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (source, evaluated) in source_cases.iter().zip(evaluated_cases) {
        let id = source["id"]
            .as_str()
            .ok_or_else(|| "Validated source case is missing id".to_string())?;
        let tags = match source.get("tags") {
            None => continue,
            Some(value) => value
                .as_array()
                .ok_or_else(|| format!("Case '{id}' tags must be an array of strings"))?,
        };
        if tags.len() > MAX_TAGS_PER_CASE {
            return Err(format!(
                "Case '{id}' has more than {MAX_TAGS_PER_CASE} tags"
            ));
        }
        let mut seen = BTreeSet::new();
        for tag in tags {
            let tag = tag
                .as_str()
                .ok_or_else(|| format!("Case '{id}' tags must contain only strings"))?;
            if tag.trim().is_empty() || tag.len() > MAX_TAG_BYTES {
                return Err(format!(
                    "Case '{id}' tags must be 1–{MAX_TAG_BYTES} nonblank bytes"
                ));
            }
            if !seen.insert(tag) {
                return Err(format!("Case '{id}' contains duplicate tag '{tag}'"));
            }
            let result = evaluated
                .get("result")
                .cloned()
                .ok_or_else(|| format!("Validated result for case '{id}' is missing"))?;
            groups.entry(tag.to_owned()).or_default().push(result);
            group_case_ids
                .entry(tag.to_owned())
                .or_default()
                .push(id.to_owned());
        }
    }

    let groups = groups
        .into_iter()
        .map(|(tag, results)| {
            let case_ids = group_case_ids.remove(&tag).unwrap_or_default();
            json!({
                "tag": tag,
                "case_ids": case_ids,
                "aggregate": crate::protocols::aggregate_eval_results(&results),
            })
        })
        .collect::<Vec<_>>();
    let tag_count = groups.len();
    Ok(json!({"groups": groups, "tag_count": tag_count}))
}

#[cfg(test)]
mod tests {
    use super::aggregate_eval_artifact_by_tag;
    use crate::protocols::evaluate_case_suite;
    use serde_json::json;

    fn artifact() -> serde_json::Value {
        evaluate_case_suite(&[
            json!({"id":"good-a", "tags":["safety", "tool"], "observed":{"content":"ok", "history":[], "duration_ms":2.0, "total_tokens":4, "total_cost_usd":0.01}, "expected":{"expected_output_contains":"ok"}}),
            json!({"id":"bad-a", "tags":["safety"], "observed":{"content":"bad", "history":[], "duration_ms":4.0, "total_tokens":10, "total_cost_usd":0.03}, "expected":{"expected_output_contains":"ok"}}),
            json!({"id":"untagged", "observed":{"content":"ok", "history":[]}, "expected":{"expected_output_contains":"ok"}}),
        ]).unwrap()
    }

    #[test]
    fn computes_deterministic_per_tag_case_and_cost_metrics() {
        let report = aggregate_eval_artifact_by_tag(&artifact()).unwrap();
        assert_eq!(report["tag_count"], 2);
        assert_eq!(report["groups"][0]["tag"], "safety");
        assert_eq!(report["groups"][0]["case_ids"], json!(["good-a", "bad-a"]));
        assert_eq!(report["groups"][0]["aggregate"]["total"], 2);
        assert_eq!(report["groups"][0]["aggregate"]["passed"], 1);
        assert_eq!(report["groups"][0]["aggregate"]["total_tokens"], 14);
        assert_eq!(report["groups"][1]["tag"], "tool");
        assert_eq!(report["groups"][1]["aggregate"]["total"], 1);
        assert_eq!(aggregate_eval_artifact_by_tag(&artifact()).unwrap(), report);
    }

    #[test]
    fn rejects_tampered_artifacts_and_duplicate_tags() {
        let mut tampered = artifact();
        tampered["aggregate"]["passed"] = json!(999);
        assert!(aggregate_eval_artifact_by_tag(&tampered)
            .unwrap_err()
            .contains("does not match"));

        let invalid = evaluate_case_suite(&[
            json!({"id":"dup", "tags":["safety", "safety"], "observed":{"content":"ok", "history":[]}, "expected":{}})
        ]).unwrap();
        assert!(aggregate_eval_artifact_by_tag(&invalid)
            .unwrap_err()
            .contains("duplicate tag"));
    }
}

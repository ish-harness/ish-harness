use ish_eval::diff_eval_artifacts;
use serde_json::json;

#[test]
fn test_diff_eval_artifacts_version_check() {
    let invalid = json!({"artifact_version": 1});
    let result = diff_eval_artifacts(&invalid, &invalid);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("version 2"));
}

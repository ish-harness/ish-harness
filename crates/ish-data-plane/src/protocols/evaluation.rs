use crate::types::{ChatMessage, ToolCall};
use regex::Regex;
use serde_json::{json, Value};

/// One exact tool-call expectation for an evaluation trajectory.
/// Tool-call IDs are deliberately omitted because providers generate them;
/// name and JSON arguments are the portable semantic contract.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ExpectedToolCall {
    pub name: String,
    pub arguments: Value,
}

/// Validate and normalize host-side evaluation cases before agents are run.
/// The host SDKs schedule model calls, while this shared contract owns input,
/// ID, assertion, and size validation for every language binding.
pub fn validate_eval_cases(cases: &[Value]) -> Result<Vec<Value>, String> {
    const MAX_CASES: usize = 1_000;
    const MAX_EXPECTED_BYTES: usize = 4 * 1024 * 1024;
    const EXPECTED_KEYS: &[&str] = &[
        "expected_tools",
        "forbidden_tools",
        "expected_output_contains",
        "expected_regex",
        "max_turns",
        "max_tokens",
        "expected_output_schema",
        "expected_tool_sequence",
        "expected_tool_calls",
    ];
    if cases.len() > MAX_CASES {
        return Err(format!("Evaluation suite exceeds {MAX_CASES} cases"));
    }
    let mut seen = std::collections::HashSet::with_capacity(cases.len());
    let mut normalized = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        let object = case
            .as_object()
            .ok_or_else(|| format!("Evaluation case at index {index} must be an object"))?;
        let input = object
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Evaluation case at index {index} requires string input"))?;
        let id = match object.get("id") {
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            Some(Value::Null) | None | Some(Value::String(_)) => {
                crate::protocols::evaluation_case_id(input)
            }
            Some(_) => {
                return Err(format!(
                    "Evaluation case at index {index} id must be a string"
                ))
            }
        };
        if id.is_empty() || id.len() > 128 {
            return Err(format!(
                "Evaluation case at index {index} requires an id of 1–128 bytes"
            ));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("Duplicate evaluation case id: {id}"));
        }
        let mut expected = serde_json::Map::new();
        for (key, value) in object {
            if key == "input" || key == "id" {
                continue;
            }
            if !EXPECTED_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "Evaluation case '{id}' has unsupported assertion: {key}"
                ));
            }
            // SDK DTO serializers may include optional assertion fields as
            // JSON null. Treat known optional assertions as omitted so Rust
            // owns one contract for every language's optional-field encoding.
            if value.is_null() {
                continue;
            }
            let valid = match key.as_str() {
                "expected_tools" | "forbidden_tools" | "expected_tool_sequence" => value
                    .as_array()
                    .is_some_and(|array| array.iter().all(Value::is_string)),
                "expected_tool_calls" => {
                    serde_json::from_value::<Vec<ExpectedToolCall>>(value.clone()).is_ok()
                }
                "expected_output_contains" | "expected_regex" => value.is_string(),
                "max_turns" | "max_tokens" => value.as_u64().is_some(),
                "expected_output_schema" => value.is_object(),
                _ => false,
            };
            if !valid {
                return Err(format!(
                    "Evaluation case '{id}' has invalid value for assertion '{key}'"
                ));
            }
            expected.insert(key.clone(), value.clone());
        }
        let expected_bytes = serde_json::to_vec(&Value::Object(expected.clone()))
            .map_err(|error| error.to_string())?;
        if expected_bytes.len() > MAX_EXPECTED_BYTES {
            return Err("Evaluation suite exceeds 4 MiB of expected input data".into());
        }
        let mut normalized_case = object.clone();
        normalized_case.insert("id".into(), Value::String(id));
        normalized.push(Value::Object(normalized_case));
    }
    Ok(normalized)
}

/// Compare an observed ordered tool trajectory against exact names and JSON
/// arguments. JSON object key order is ignored by `serde_json::Value` equality.
pub fn evaluate_expected_tool_calls(
    observed: &[ToolCall],
    expected: &[ExpectedToolCall],
) -> Vec<String> {
    let mut failures = Vec::new();
    if observed.len() != expected.len() {
        failures.push(format!(
            "Tool call count mismatch: expected {}, got {}",
            expected.len(),
            observed.len()
        ));
    }
    for (index, (actual, wanted)) in observed.iter().zip(expected).enumerate() {
        if actual.name != wanted.name || actual.arguments != wanted.arguments {
            let expected_arguments = serde_json::to_string(&wanted.arguments)
                .unwrap_or_else(|_| "<unserializable>".to_string());
            let actual_arguments = serde_json::to_string(&actual.arguments)
                .unwrap_or_else(|_| "<unserializable>".to_string());
            failures.push(format!(
                "Tool call mismatch at index {index}: expected {}({}), got {}({})",
                wanted.name, expected_arguments, actual.name, actual_arguments
            ));
        }
    }
    failures
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_case_assertions(
    content: &str,
    turns: usize,
    total_tokens: usize,
    tools_called: &[String],
    expected_tools: Option<&[String]>,
    forbidden_tools: Option<&[String]>,
    expected_output_contains: Option<&str>,
    expected_regex: Option<&str>,
    expected_output_schema: Option<&Value>,
    expected_tool_sequence: Option<&[String]>,
    max_turns: Option<usize>,
    max_tokens: Option<usize>,
) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(exp) = expected_tools {
        for r in exp {
            if !tools_called.contains(r) {
                failures.push(format!("Missing required tool: '{}'", r));
            }
        }
    }
    if let Some(forb) = forbidden_tools {
        for f in forb {
            if tools_called.contains(f) {
                failures.push(format!("Invoked forbidden tool: '{}'", f));
            }
        }
    }
    if let Some(expected) = expected_tool_sequence {
        if tools_called != expected {
            failures.push(format!(
                "Tool sequence mismatch: expected {:?}, got {:?}",
                expected, tools_called
            ));
        }
    }
    if let Some(sub) = expected_output_contains {
        if !content.to_lowercase().contains(&sub.to_lowercase()) {
            failures.push(format!("Output missing substring: '{}'", sub));
        }
    }
    if let Some(pat) = expected_regex {
        match Regex::new(pat) {
            Ok(re) if !re.is_match(content) => {
                failures.push(format!("Output did not match regex: '{}'", pat));
            }
            Ok(_) => {}
            Err(error) => failures.push(format!(
                "Invalid expected regex pattern '{}': {}",
                pat, error
            )),
        }
    }
    if let Some(schema) = expected_output_schema {
        match serde_json::from_str::<Value>(content) {
            Ok(output) => {
                let schema_errors = crate::abi::validate_json(&output, schema);
                failures.extend(
                    schema_errors.into_iter().map(|error| {
                        format!("Structured output schema validation failed: {error}")
                    }),
                );
            }
            Err(error) => failures.push(format!("Structured output is not valid JSON: {}", error)),
        }
    }
    if let Some(mt) = max_turns {
        if turns > mt {
            failures.push(format!("Exceeded max turns: {} > {}", turns, mt));
        }
    }
    if let Some(mtok) = max_tokens {
        if total_tokens > mtok {
            failures.push(format!("Exceeded token limit: {} > {}", total_tokens, mtok));
        }
    }
    failures
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_case_result(
    content: &str,
    history: &[ChatMessage],
    duration_ms: f64,
    total_tokens: usize,
    total_cost_usd: f64,
    expected_tools: Option<&[String]>,
    forbidden_tools: Option<&[String]>,
    expected_output_contains: Option<&str>,
    expected_regex: Option<&str>,
    expected_output_schema: Option<&Value>,
    expected_tool_sequence: Option<&[String]>,
    expected_tool_calls: Option<&[ExpectedToolCall]>,
    max_turns: Option<usize>,
    max_tokens: Option<usize>,
) -> Value {
    let tools_called: Vec<String> = history
        .iter()
        .filter(|message| message.role == "assistant")
        .flat_map(|message| {
            message
                .tool_calls
                .iter()
                .flatten()
                .map(|call| call.name.clone())
        })
        .collect();
    let turns = history
        .iter()
        .filter(|message| message.role == "assistant")
        .count();
    let mut failures = evaluate_case_assertions(
        content,
        turns,
        total_tokens,
        &tools_called,
        expected_tools,
        forbidden_tools,
        expected_output_contains,
        expected_regex,
        expected_output_schema,
        expected_tool_sequence,
        max_turns,
        max_tokens,
    );
    if let Some(expected_tool_calls) = expected_tool_calls {
        let observed_tool_calls: Vec<_> = history
            .iter()
            .filter(|message| message.role == "assistant")
            .flat_map(|message| message.tool_calls.iter().flatten().cloned())
            .collect();
        failures.extend(evaluate_expected_tool_calls(
            &observed_tool_calls,
            expected_tool_calls,
        ));
    }
    json!({
        "passed": failures.is_empty(), "turns": turns, "duration_ms": duration_ms,
        "tokens": total_tokens, "cost_usd": total_cost_usd, "tools_called": tools_called,
        "failure_reasons": failures, "output": content,
    })
}

/// Construct the common failed-case result when agent execution itself fails.
/// Error text is bounded here so SDK adapters preserve the same result shape
/// and truncation rule regardless of their host language.
pub fn evaluate_case_execution_failure(
    case_id: Option<&str>,
    error: &str,
    duration_ms: f64,
) -> Value {
    let error: String = error.chars().take(4096).collect();
    let mut result = json!({
        "passed": false,
        "turns": 0,
        "duration_ms": duration_ms,
        "tokens": 0,
        "cost_usd": 0.0,
        "tools_called": [],
        "failure_reasons": [format!("Execution exception: {error}")],
        "execution_error": error,
        "output": ""
    });
    if let Some(case_id) = case_id {
        result["case_id"] = Value::String(case_id.to_string());
    }
    result
}

pub fn aggregate_eval_results(results: &[Value]) -> Value {
    let total = results.len();
    let passed = results
        .iter()
        .filter(|result| result.get("passed").and_then(Value::as_bool) == Some(true))
        .count();
    let total_tokens = results
        .iter()
        .filter_map(|result| result.get("tokens").and_then(Value::as_u64))
        .fold(0_u64, u64::saturating_add);
    let total_cost_usd = results
        .iter()
        .filter_map(|result| result.get("cost_usd").and_then(Value::as_f64))
        .fold(0.0_f64, saturating_nonnegative_finite_add);
    let duration_sum = results
        .iter()
        .filter_map(|result| result.get("duration_ms").and_then(Value::as_f64))
        .fold(0.0_f64, saturating_nonnegative_finite_add);
    json!({
        "total": total, "passed": passed, "failed": total - passed,
        "accuracy_pct": if total == 0 { 0.0 } else { passed as f64 / total as f64 * 100.0 },
        "avg_duration_ms": if total == 0 { 0.0 } else { duration_sum / total as f64 },
        "total_tokens": total_tokens, "total_cost_usd": total_cost_usd,
    })
}

/// The value with every whole-number float as the integer of that value (`2.0` and `2` are one number: languages print
/// them differently). Digests are taken over this form, so a digest never depends on how a host printed a number.
pub fn normalize_integral_numbers(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(normalize_integral_numbers).collect()),
        Value::Object(items) => Value::Object(
            items
                .iter()
                .map(|(key, item)| (key.clone(), normalize_integral_numbers(item)))
                .collect(),
        ),
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap_or_default();
            if float.is_finite() && float.fract() == 0.0 && float >= 0.0 && float < u64::MAX as f64
            {
                serde_json::Number::from(float as u64).into()
            } else if float.is_finite()
                && float.fract() == 0.0
                && float >= i64::MIN as f64
                && float < 0.0
            {
                serde_json::Number::from(float as i64).into()
            } else {
                value.clone()
            }
        }
        _ => value.clone(),
    }
}

/// Build a deterministic, bounded evaluation artifact from already observed runs.
/// Each case has an `id`, an `observed` result (`content`, `history`, metrics),
/// and an `expected` object using the same assertions as `eval.case`.
pub fn evaluate_case_suite(cases: &[Value]) -> Result<Value, String> {
    const MAX_CASES: usize = 1_000;
    const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
    if cases.len() > MAX_CASES {
        return Err(format!("Evaluation suite exceeds {MAX_CASES} cases"));
    }
    let input =
        crate::canonical_json::to_vec(&normalize_integral_numbers(&Value::Array(cases.to_vec())))
            .map_err(|error| error.to_string())?;
    if input.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "Evaluation suite exceeds {MAX_INPUT_BYTES} input bytes"
        ));
    }
    let input_sha256 = crate::crypto::hash_sha256(&input);
    let source_cases = cases.to_vec();
    let mut seen = std::collections::HashSet::with_capacity(cases.len());
    let mut results = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        let id = case.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || id.len() > 128 {
            return Err(format!(
                "Evaluation case at index {index} requires an id of 1–128 bytes"
            ));
        }
        if !seen.insert(id) {
            return Err(format!("Duplicate evaluation case id '{id}'"));
        }
        if let Some(input) = case.get("input") {
            if !input.is_string() {
                return Err(format!("Case '{id}' input must be a string when present"));
            }
        }
        let observed = case
            .get("observed")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("Evaluation case '{id}' requires an observed object"))?;
        let expected = case
            .get("expected")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("Evaluation case '{id}' requires an expected object"))?;
        let string_list = |key: &str| -> Result<Option<Vec<String>>, String> {
            expected
                .get(key)
                .map(|value| {
                    value
                        .as_array()
                        .ok_or_else(|| format!("Case '{id}' expected.{key} must be an array"))?
                        .iter()
                        .map(|item| {
                            item.as_str().map(str::to_owned).ok_or_else(|| {
                                format!("Case '{id}' expected.{key} entries must be strings")
                            })
                        })
                        .collect()
                })
                .transpose()
        };
        let history: Vec<ChatMessage> = serde_json::from_value(
            observed
                .get("history")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
        .map_err(|error| format!("Case '{id}' observed.history is invalid: {error}"))?;
        let expected_calls = expected
            .get("expected_tool_calls")
            .cloned()
            .map(serde_json::from_value::<Vec<ExpectedToolCall>>)
            .transpose()
            .map_err(|error| format!("Case '{id}' expected_tool_calls is invalid: {error}"))?;
        let mut result = evaluate_case_result(
            observed
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or(""),
            &history,
            observed
                .get("duration_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            observed
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            observed
                .get("total_cost_usd")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            string_list("expected_tools")?.as_deref(),
            string_list("forbidden_tools")?.as_deref(),
            expected
                .get("expected_output_contains")
                .and_then(Value::as_str),
            expected.get("expected_regex").and_then(Value::as_str),
            expected.get("expected_output_schema"),
            string_list("expected_tool_sequence")?.as_deref(),
            expected_calls.as_deref(),
            expected
                .get("max_turns")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
            expected
                .get("max_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as usize),
        );
        if let Some(execution_error) = observed.get("execution_error").and_then(Value::as_str) {
            let bounded_error: String = execution_error.chars().take(4_096).collect();
            if let Some(failures) = result
                .get_mut("failure_reasons")
                .and_then(Value::as_array_mut)
            {
                failures.push(Value::String(format!(
                    "Execution exception: {bounded_error}"
                )));
            }
            result["passed"] = Value::Bool(false);
        }
        results.push(json!({"id": id, "result": result}));
    }
    let aggregate = aggregate_eval_results(
        &results
            .iter()
            .map(|entry| entry["result"].clone())
            .collect::<Vec<_>>(),
    );
    let mut artifact = json!({
        "artifact_version": 2,
        "input_sha256": input_sha256,
        "source_cases": source_cases,
        "aggregate": aggregate,
        "cases": results,
    });
    let report_sha256 = crate::crypto::hash_sha256(
        &crate::canonical_json::to_vec(&normalize_integral_numbers(&artifact))
            .map_err(|error| error.to_string())?,
    );
    artifact["report_sha256"] = Value::String(report_sha256);
    Ok(artifact)
}

#[cfg(test)]
mod eval_suite_tests {
    use super::{evaluate_case_execution_failure, evaluate_case_suite, validate_eval_cases};
    use serde_json::json;

    #[test]
    fn digests_do_not_depend_on_how_a_host_prints_a_whole_number() {
        let case = |duration: serde_json::Value| {
            json!({
                "id": "answer-1",
                "observed": {"content":"42", "history":[], "duration_ms":duration, "total_tokens":3},
                "expected": {"expected_output_contains":"42"}
            })
        };
        let printed_whole = evaluate_case_suite(&[case(json!(2.0))]).unwrap();
        let printed_integer = evaluate_case_suite(&[case(json!(2))]).unwrap();
        assert_eq!(
            printed_whole["input_sha256"],
            printed_integer["input_sha256"]
        );
        assert_eq!(
            printed_whole["report_sha256"],
            printed_integer["report_sha256"]
        );
    }

    #[test]
    fn artifact_is_repeatable_and_contains_per_case_and_aggregate_results() {
        let cases = vec![
            json!({
                "id": "answer-1",
                "observed": {"content":"42", "history":[], "duration_ms":2.0, "total_tokens":3},
                "expected": {"expected_output_contains":"42"}
            }),
            json!({
                "id": "answer-2",
                "observed": {"content":"no", "history":[]},
                "expected": {"expected_output_contains":"42"}
            }),
        ];
        let first = evaluate_case_suite(&cases).unwrap();
        let second = evaluate_case_suite(&cases).unwrap();
        assert_eq!(first, second);
        assert_eq!(first["artifact_version"], 2);
        assert_eq!(first["aggregate"]["total"], 2);
        assert_eq!(first["aggregate"]["passed"], 1);
        assert_eq!(first["cases"][0]["id"], "answer-1");
        assert_eq!(first["cases"][0]["result"]["passed"], true);
        assert_eq!(first["cases"][1]["result"]["passed"], false);
        assert_eq!(first["input_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(first["report_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(
            first["source_cases"],
            serde_json::Value::Array(cases.clone())
        );
        assert_eq!(
            evaluate_case_suite(first["source_cases"].as_array().unwrap()).unwrap(),
            first
        );
    }

    #[test]
    fn artifact_replay_roundtrips_nontrivial_float_metrics() {
        let cases = vec![json!({
            "id": "fractional-metric",
            "observed": {
                "content": "ok",
                "history": [],
                "duration_ms": 0.43391700000000005,
                "total_cost_usd": 0.017300000000000002
            },
            "expected": {}
        })];
        let artifact = evaluate_case_suite(&cases).unwrap();
        let encoded = serde_json::to_vec(&artifact).unwrap();
        let decoded: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        let replayed = evaluate_case_suite(decoded["source_cases"].as_array().unwrap()).unwrap();
        assert_eq!(decoded["input_sha256"], replayed["input_sha256"]);
        assert_eq!(decoded["report_sha256"], replayed["report_sha256"]);
        assert_eq!(decoded, replayed);
    }

    #[test]
    fn artifact_replay_preserves_live_execution_exceptions_as_failed_cases() {
        let cases = vec![json!({
            "id": "raised",
            "observed": {"execution_error": "provider timeout", "history": []},
            "expected": {}
        })];
        let artifact = evaluate_case_suite(&cases).unwrap();
        assert_eq!(artifact["cases"][0]["result"]["passed"], false);
        assert_eq!(
            artifact["cases"][0]["result"]["failure_reasons"][0],
            "Execution exception: provider timeout"
        );
        assert_eq!(
            evaluate_case_suite(artifact["source_cases"].as_array().unwrap()).unwrap(),
            artifact
        );
    }

    #[test]
    fn execution_failure_result_is_bounded_and_has_shared_shape() {
        let failure = evaluate_case_execution_failure(Some("case-7"), &"é".repeat(4097), 12.5);
        assert_eq!(failure["case_id"], "case-7");
        assert_eq!(failure["passed"], false);
        assert_eq!(failure["duration_ms"], 12.5);
        assert_eq!(
            failure["failure_reasons"][0]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            4096 + "Execution exception: ".len()
        );
        assert_eq!(
            failure["execution_error"].as_str().unwrap().chars().count(),
            4096
        );
        assert_eq!(failure["tokens"], 0);
        assert_eq!(failure["output"], "");
    }

    #[test]
    fn artifact_rejects_duplicate_ids_and_malformed_assertions() {
        let duplicate = vec![
            json!({"id":"same", "observed":{}, "expected":{}}),
            json!({"id":"same", "observed":{}, "expected":{}}),
        ];
        assert!(evaluate_case_suite(&duplicate)
            .unwrap_err()
            .contains("Duplicate"));
        let malformed = vec![json!({"id":"one", "observed":{}, "expected":{"expected_tools":[1]}})];
        assert!(evaluate_case_suite(&malformed)
            .unwrap_err()
            .contains("entries must be strings"));
    }

    #[test]
    fn input_case_validation_normalizes_ids_and_rejects_invalid_cases() {
        let normalized = validate_eval_cases(&[json!({
            "input": "question", "expected_output_contains": "answer"
        })])
        .unwrap();
        assert_eq!(
            normalized[0]["id"],
            crate::protocols::evaluation_case_id("question")
        );
        assert!(validate_eval_cases(&[
            json!({"input":"one", "id":"duplicate"}),
            json!({"input":"two", "id":"duplicate"}),
        ])
        .unwrap_err()
        .contains("Duplicate"));
        assert!(
            validate_eval_cases(&[json!({"input":"question", "unknown_assertion":true})])
                .unwrap_err()
                .contains("unsupported assertion")
        );
        assert!(
            validate_eval_cases(&[json!({"input":"question", "max_tokens":-1})])
                .unwrap_err()
                .contains("invalid value")
        );
        let null_optional = validate_eval_cases(&[json!({
            "input": "question", "expected_output_contains": null
        })])
        .unwrap();
        assert_eq!(null_optional[0]["input"], "question");
        assert!(
            validate_eval_cases(&[json!({"input":"question", "unknown":null})])
                .unwrap_err()
                .contains("unsupported assertion")
        );
    }
}

fn saturating_nonnegative_finite_add(total: f64, value: f64) -> f64 {
    if value < 0.0 {
        return total;
    }
    let sum = total + value;
    if sum.is_finite() {
        sum
    } else if sum.is_sign_negative() {
        -f64::MAX
    } else {
        f64::MAX
    }
}

#[cfg(test)]
mod evaluation_aggregation_tests {
    use super::aggregate_eval_results;
    use serde_json::json;

    #[test]
    fn evaluation_aggregation_saturates_extreme_usage_totals() {
        let aggregate = aggregate_eval_results(&[
            json!({"passed": true, "tokens": u64::MAX, "cost_usd": f64::MAX, "duration_ms": f64::MAX}),
            json!({"passed": false, "tokens": 1, "cost_usd": f64::MAX, "duration_ms": f64::MAX}),
            json!({"passed": false, "tokens": 0, "cost_usd": -1.0, "duration_ms": -1.0}),
        ]);

        assert_eq!(aggregate["total_tokens"], json!(u64::MAX));
        assert_eq!(aggregate["total_cost_usd"].as_f64(), Some(f64::MAX));
        assert_eq!(aggregate["avg_duration_ms"].as_f64(), Some(f64::MAX / 3.0));
    }
}

#[cfg(test)]
mod expected_tool_call_tests {
    use super::{evaluate_expected_tool_calls, ExpectedToolCall};
    use crate::types::ToolCall;
    use serde_json::json;

    fn actual(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "provider-generated-id".into(),
            name: name.into(),
            arguments,
        }
    }

    fn expected(name: &str, arguments: serde_json::Value) -> ExpectedToolCall {
        ExpectedToolCall {
            name: name.into(),
            arguments,
        }
    }

    #[test]
    fn exact_tool_call_assertion_matches_names_and_json_arguments() {
        let observed = vec![actual("lookup", json!({"city": "Oslo", "units": "c"}))];
        let expected = vec![expected("lookup", json!({"units": "c", "city": "Oslo"}))];
        assert!(evaluate_expected_tool_calls(&observed, &expected).is_empty());
    }

    #[test]
    fn exact_tool_call_assertion_reports_missing_and_extra_calls() {
        let expected = vec![expected("lookup", json!({"city": "Oslo"}))];
        let missing = evaluate_expected_tool_calls(&[], &expected);
        assert_eq!(missing, ["Tool call count mismatch: expected 1, got 0"]);

        let extra = evaluate_expected_tool_calls(
            &[
                actual("lookup", json!({"city": "Oslo"})),
                actual("format", json!({"temperature": 7})),
            ],
            &expected,
        );
        assert_eq!(extra, ["Tool call count mismatch: expected 1, got 2"]);
    }

    #[test]
    fn exact_tool_call_assertion_reports_name_and_argument_mismatches() {
        let failures = evaluate_expected_tool_calls(
            &[actual("lookup", json!({"city": "Bergen"}))],
            &[expected("weather", json!({"city": "Oslo"}))],
        );
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("Tool call mismatch at index 0"));
        assert!(failures[0].contains("expected weather({\"city\":\"Oslo\"})"));
        assert!(failures[0].contains("got lookup({\"city\":\"Bergen\"})"));
    }
}

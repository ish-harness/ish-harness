//! Tool-call arguments as models write them (plan A.2).
//!
//! Each tool's published schema names one argument per parameter. Models emit
//! variants (`file_path`, `cmd`, `old_str`, ...). The variants are accepted
//! here, never in a schema, an SDK or the docs, and rewritten to the schema's
//! own name before the call is checked and run. A bad call is answered with an
//! error that lists every parameter, so the model can fix it in one turn.

use serde_json::{json, Value};

pub use ish_data_plane::tool_arguments::{
    describe_parameters, normalize_arguments, schema_properties,
};
use ish_data_plane::tool_arguments::{required, type_label};

fn json_type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|f| f.fract() == 0.0)
        }
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// The argument sets an unfoldable tool is actually called with. An array given for a parameter whose
/// schema type is not an array is unfolded into one call per element, so each element is what must match
/// the declared type. Without such an array this is the arguments as given; with an empty one it is none.
pub fn unfolded_arguments(schema: &Value, arguments: &Value) -> Vec<Value> {
    let Some(args) = arguments.as_object() else {
        return vec![arguments.clone()];
    };
    let properties = schema_properties(schema);
    let unfolded: Vec<(&String, &Vec<Value>)> = args
        .iter()
        .filter_map(|(name, value)| {
            let items = value.as_array()?;
            let declared = properties
                .iter()
                .find(|(prop, _)| prop == name)
                .and_then(|(_, prop)| prop.get("type").cloned())?;
            let accepts_array = match &declared {
                Value::String(t) => t == "array",
                Value::Array(ts) => ts.iter().any(|t| t.as_str() == Some("array")),
                _ => true,
            };
            (!accepts_array).then_some((name, items))
        })
        .collect();
    if unfolded.is_empty() {
        return vec![arguments.clone()];
    }
    // An empty array unfolds into no calls; the unfolding step reports that case itself.
    if unfolded.iter().any(|(_, items)| items.is_empty()) {
        return Vec::new();
    }
    let calls = unfolded
        .iter()
        .map(|(_, items)| items.len())
        .max()
        .unwrap_or(0);
    (0..calls)
        .map(|index| {
            let mut call = args.clone();
            for (name, items) in &unfolded {
                call.insert((*name).clone(), items[index.min(items.len() - 1)].clone());
            }
            Value::Object(call)
        })
        .collect()
}

/// Check required parameters and the declared type of each given one. The
/// error names every problem and lists every parameter.
pub fn validate_arguments(tool: &str, schema: &Value, arguments: &Value) -> Result<(), String> {
    let Some(args) = arguments.as_object() else {
        return Err(format!(
            "Invalid arguments for '{tool}': expected a JSON object.\nParameters:\n{}",
            describe_parameters(schema)
        ));
    };
    let mut problems = Vec::new();
    for name in required(schema) {
        if !args.contains_key(&name) {
            problems.push(format!("missing required parameter '{name}'"));
        }
    }
    for (name, prop) in schema_properties(schema) {
        let (Some(value), Some(t)) = (args.get(&name), prop.get("type")) else {
            continue;
        };
        let ok = match t {
            Value::String(t) => json_type_matches(t, value),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| json_type_matches(t, value)),
            _ => true,
        };
        if !ok {
            problems.push(format!(
                "parameter '{name}' must be of type {}",
                type_label(&prop)
            ));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Invalid arguments for '{tool}': {}.\nParameters:\n{}",
        problems.join("; "),
        describe_parameters(schema)
    ))
}

/// Result text for a call to a tool that is not mounted.
pub fn unknown_tool_message(name: &str, available: &[String]) -> String {
    let mut names = available.to_vec();
    names.sort();
    format!(
        "Unknown tool '{name}'. Available tools: {}.",
        if names.is_empty() {
            "(none)".to_string()
        } else {
            names.join(", ")
        }
    )
}

/// Result text for a call whose arguments were not valid JSON.
pub fn malformed_json_message(tool: &str, raw: &str, schema: Option<&Value>) -> String {
    let shown: String = raw.chars().take(200).collect();
    let mut msg = format!(
        "The arguments of your call to '{tool}' were not valid JSON ({shown}{}). Send the call again with a valid JSON object.",
        if raw.chars().count() > 200 { "…" } else { "" }
    );
    if let Some(schema) = schema {
        msg.push_str("\nParameters:\n");
        msg.push_str(&describe_parameters(schema));
    }
    msg
}

/// Argument-less helper for tests and callers: wrap a raw string as the
/// non-object argument a malformed call carries.
pub fn raw_arguments_value(raw: &str) -> Value {
    json!(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalize_arguments(schema: &Value, arguments: Value) -> Value {
        super::normalize_arguments(
            schema,
            arguments,
            ish_data_plane::tool_arguments::OWN_SPELLINGS,
        )
    }

    fn edit_schema() -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "edits":{"type":"array"}},
            "required":["path","edits"]})
    }
    fn bash_schema() -> Value {
        json!({"type":"object","properties":{
            "command":{"type":"string"},"timeout":{"type":"integer"}},
            "required":["command"]})
    }
    fn write_schema() -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]})
    }

    #[test]
    fn task_tool_names_are_normalised_before_validation() {
        let schema = json!({"type":"object","properties":{
            "subagent_name":{"type":"string"},"prompt":{"type":"string"}},
            "required":["subagent_name","prompt"]});
        let out = normalize_arguments(
            &schema,
            json!({"subagent_type":"reviewer","description":"look"}),
        );
        assert_eq!(out, json!({"subagent_name":"reviewer","prompt":"look"}));
        assert!(validate_arguments("task", &schema, &out).is_ok());
    }

    #[test]
    fn path_variants_are_rewritten() {
        for variant in ["file_path", "filePath", "path"] {
            let out =
                normalize_arguments(&write_schema(), json!({variant: "a.txt", "contents": "hi"}));
            assert_eq!(out, json!({"path":"a.txt","content":"hi"}), "{variant}");
        }
    }

    #[test]
    fn cmd_becomes_command() {
        let out = normalize_arguments(&bash_schema(), json!({"cmd":"ls","timeout":5}));
        assert_eq!(out, json!({"command":"ls","timeout":5}));
    }

    #[test]
    fn flat_edit_is_one_edit_and_variants_apply() {
        let out = normalize_arguments(
            &edit_schema(),
            json!({"file_path":"a","old_str":"x","new_str":"y"}),
        );
        assert_eq!(
            out,
            json!({"path":"a","edits":[{"old_string":"x","new_string":"y"}]})
        );
        // a proper edits array is left alone
        let proper = json!({"path":"a","edits":[{"old_string":"x","new_string":"y"}]});
        assert_eq!(normalize_arguments(&edit_schema(), proper.clone()), proper);
    }

    #[test]
    fn cwd_and_workdir_run_the_command_in_that_folder() {
        for key in ["cwd", "workdir"] {
            let out = normalize_arguments(&bash_schema(), json!({"command":"ls", key:"/tmp/it's"}));
            let cmd = out["command"].as_str().unwrap();
            assert!(cmd.starts_with("cd '/tmp/it'\\''s' && "), "{cmd}");
            assert!(out.get(key).is_none());
        }
        // a tool that declares cwd keeps it
        let schema = json!({"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"}}});
        let args = json!({"command":"ls","workdir":"/x"});
        assert_eq!(
            normalize_arguments(&schema, args),
            json!({"command":"ls","cwd":"/x"})
        );
    }

    #[test]
    fn canonical_argument_wins_over_alias() {
        let out = normalize_arguments(
            &write_schema(),
            json!({"path":"a","file_path":"b","content":"c"}),
        );
        assert_eq!(out["path"], "a");
    }

    #[test]
    fn validation_error_lists_every_parameter() {
        let err = validate_arguments("read", &json!({"type":"object","properties":{
            "path":{"type":"string","description":"file"},"offset":{"type":"integer"},"limit":{"type":"integer"}},
            "required":["path"]}), &json!({"offset":"x"})).unwrap_err();
        assert!(err.contains("missing required parameter 'path'"), "{err}");
        assert!(err.contains("'offset' must be of type integer"), "{err}");
        for p in [
            "- path (string, required)",
            "- offset (integer)",
            "- limit (integer)",
        ] {
            assert!(err.contains(p), "{p} in {err}");
        }
        assert!(validate_arguments("read", &bash_schema(), &json!({"command":"x"})).is_ok());
    }

    #[test]
    fn non_object_arguments_are_an_error_not_a_crash() {
        let err = validate_arguments("bash", &bash_schema(), &json!("{oops")).unwrap_err();
        assert!(err.contains("expected a JSON object"));
        let m = malformed_json_message("bash", "{\"command\": \"ls", Some(&bash_schema()));
        assert!(m.contains("not valid JSON") && m.contains("- command (string, required)"));
    }

    #[test]
    fn unknown_tool_lists_the_available_ones() {
        let m = unknown_tool_message("execute", &["read".into(), "bash".into()]);
        assert_eq!(m, "Unknown tool 'execute'. Available tools: bash, read.");
    }
}

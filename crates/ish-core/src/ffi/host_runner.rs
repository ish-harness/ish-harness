//! Portable decisions of a host-object agent runner (an SDK whose runner is built from live host
//! objects: a model object, tool objects, native handles).
//!
//! * `agent.host_runner.prepare` turns what the host read off those objects into the `agent.run`
//!   request: model configuration normalisation (Rust-run provider vs host-served model, model
//!   timeout override), tool descriptor defaults and schema selection, artifact-barrier options,
//!   handle fields and the draft-model marker.
//!
//! The host keeps only what it alone can do: reading attributes and calling methods of its own
//! objects. A failed run's error envelope maps to the SDK's generated typed error by its code.

use super::handles::UniversalHandleRegistry;
use super::host_wire_shape::{refusal, unknown_option};
use serde_json::{json, Map, Value};

/// Providers Rust runs itself when a host model object reports one of them as its configuration.
const RUST_PROVIDERS: &[&str] = &["openai_chat", "anthropic", "gemini", "openai_responses"];

/// Request fields a host runner may attach a native handle to.
const HANDLE_FIELDS: &[&str] = &[
    "secret_masker_handle",
    "data_policy_handle",
    "blob_table_handle",
    "object_table_handle",
    "persistence_handle",
    "context_handle",
];

/// Optional tool descriptor fields copied when the host reported a value.
const TOOL_FIELDS: &[&str] = &[
    "raw_handles",
    "exposed_to_model",
    "return_direct",
    "read_only",
    "mutates",
    "parallel_safe",
    "secret_inputs",
    "unfoldable",
    "unfold_strategy",
];

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    _reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    match op {
        "agent.host_runner.prepare" => Some(prepare(args)),
        _ => None,
    }
}

/// Truthiness of a JSON value as a dynamic host language sees it (`null`, `false`, `0`, `""`,
/// `[]` and `{}` are false).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn object_or_empty(value: Option<&Value>, name: &str) -> Result<Map<String, Value>, String> {
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(crate::ffi::invalid_type(format!(
            "agent.host_runner.prepare {name} must be an object"
        ))),
    }
}

/// The provider configuration Rust runs for a host model object, or `None` when the host must
/// serve the model itself. `config` is what the object reported (`None` when it reported nothing
/// usable); a timeout override applies to a single-provider or default configuration only. A model
/// string that names no model is refused as `agent.run`'s `model` is.
pub fn resolve_host_model_config(
    config: Option<&Value>,
    timeout: Option<&Value>,
) -> Result<Option<Value>, String> {
    // A model given by name (`provider:name`, or a name alone) is Rust's model, read as every model string is.
    let mut config = match config {
        Some(Value::Object(config)) => config.clone(),
        Some(Value::String(name)) if !name.is_empty() => {
            let config = super::agent_definition::model_configuration(name)?;
            config.as_object().cloned().unwrap_or_default()
        }
        _ => return Ok(None),
    };
    if let Some(timeout) = timeout.filter(|value| !value.is_null()) {
        let single = config.is_empty()
            || ["provider", "model", "name"]
                .iter()
                .any(|key| config.contains_key(*key));
        if !config.contains_key("providers") && single {
            config.insert("timeout".into(), timeout.clone());
        }
    }
    let rust_provider = config
        .get("provider")
        .and_then(Value::as_str)
        .is_some_and(|provider| RUST_PROVIDERS.contains(&provider));
    let defaults_only = config.keys().all(|key| key == "timeout");
    // A configuration naming a model but no provider is Rust's too: agent.run infers the provider
    // from the model name and endpoint (model.provider.resolve).
    let inferred = !config.contains_key("provider")
        && (config.contains_key("model") || config.contains_key("name"));
    let rust = truthy(config.get("providers")) || rust_provider || inferred || defaults_only;
    Ok(rust.then_some(Value::Object(config)))
}

/// The `agent.run` tool descriptor of one host tool, from the attributes the host read off it.
pub fn host_tool_descriptor(raw: &Value) -> Value {
    let field = |key: &str| raw.get(key).filter(|value| !value.is_null());
    let mut descriptor = Map::new();
    let name = field("name").filter(|value| truthy(Some(value)));
    descriptor.insert(
        "name".into(),
        name.cloned().unwrap_or_else(|| json!("unnamed_tool")),
    );
    let description = field("description").filter(|value| truthy(Some(value)));
    descriptor.insert(
        "description".into(),
        description.cloned().unwrap_or_else(|| json!("")),
    );
    // A tool's OpenAI form wins whenever it produced an object; otherwise its parameters schema.
    let parameters = match field("openai_tool") {
        Some(Value::Object(openai)) => openai
            .get("function")
            .and_then(|function| function.get("parameters"))
            .cloned(),
        _ => field("parameters_schema")
            .filter(|schema| schema.is_object())
            .cloned(),
    };
    if let Some(parameters) = parameters.filter(|value| !value.is_null()) {
        descriptor.insert("parameters".into(), parameters);
    }
    descriptor.insert(
        "requires_approval".into(),
        json!(truthy(field("requires_approval"))),
    );
    for key in TOOL_FIELDS {
        if let Some(value) = field(key) {
            descriptor.insert((*key).into(), value.clone());
        }
    }
    if truthy(field("staged")) {
        descriptor.insert("staged".into(), json!(true));
    }
    Value::Object(descriptor)
}

fn prepare(args: &Value) -> Result<Value, String> {
    let timeout = args
        .get("model_timeout_override")
        .filter(|value| !value.is_null());
    if let Some(value) = timeout {
        let seconds = (!value.is_boolean()).then(|| value.as_f64()).flatten();
        super::validate_runner_execution_options(
            &Value::Null,
            Some(seconds.ok_or_else(|| {
                crate::ffi::invalid_argument("timeout must be a positive finite number")
            })?),
        )?;
    }
    // `config_text` is a host's raw configuration text; as in 0.1.2, text that is not a JSON
    // object configures nothing, and neither does an object with a field of the wrong JSON type
    // (0.1.2 dropped such a configuration silently; the result now names the fields in `warnings`).
    let mut warnings = Vec::new();
    let config_text = args.get("config_text").and_then(Value::as_str).map(|text| {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(config)) => {
                let wrong = wrong_typed_fields(&config);
                if wrong.is_empty() {
                    Value::Object(config)
                } else {
                    warnings.push(json!(format!(
                        "config_text was ignored: {} {} the wrong JSON type",
                        wrong.join(", "),
                        if wrong.len() == 1 { "has" } else { "have" }
                    )));
                    Value::Null
                }
            }
            _ => Value::Null,
        }
    });
    let mut request = object_or_empty(config_text.as_ref().or(args.get("config")), "config")?;
    let model = resolve_host_model_config(args.get("model_config"), timeout)?;
    let host_model = model.is_none();
    let host_options = match args.get("host_model_options") {
        Some(options @ Value::Object(_)) if truthy(args.get("host_model_provider")) => {
            options.clone()
        }
        _ => json!({}),
    };
    request.remove("model");
    request.insert("model_config".into(), model.unwrap_or(host_options));
    if let Some(max_turns) = args.get("max_turns").filter(|value| !value.is_null()) {
        if max_turns.as_u64().is_none() {
            return Err(super::invalid_argument(format!(
                "max_turns must be a non-negative integer, got {max_turns}"
            )));
        }
        request.insert("max_turns".into(), max_turns.clone());
    }
    let barrier = truthy(args.get("artifact_barrier"));
    request.insert("artifact_barrier".into(), json!(barrier));
    if barrier {
        let expected = args
            .get("expected_artifacts")
            .filter(|value| !value.is_null());
        request.insert(
            "expected_artifacts".into(),
            expected.cloned().unwrap_or_else(|| json!([])),
        );
        if let Some(retries) = args
            .get("max_artifact_retries")
            .filter(|value| !value.is_null())
        {
            request.insert("max_artifact_retries".into(), retries.clone());
        }
    }
    for (key, handle) in object_or_empty(args.get("handles"), "handles")? {
        if !HANDLE_FIELDS.contains(&key.as_str()) {
            return Err(refusal(unknown_option(&key, "handles", None)));
        }
        // A policy engine the host passes with the run answers the data policy: its native handle is not sent.
        let superseded = key == "data_policy_handle" && truthy(args.get("has_policy_engine"));
        if !handle.is_null() && !superseded {
            request.insert(key, handle);
        }
    }
    // A host draft the configuration already writes stays as written, for the run to judge.
    let written = request
        .get("speculative_draft_model")
        .and_then(|draft| draft.get("host"))
        .is_some_and(|host| !host.is_null() && *host != json!(false));
    if truthy(args.get("speculative_draft_model")) && !written {
        request.insert("speculative_draft_model".into(), json!({"host": true}));
    }
    let mut tools = match request.get("tools") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let mut names = Vec::new();
    // The order of the host's primitives is Rust's: sorted by name (a stable sort keeps same-named ones in
    // the order given).
    let mut host_tools: Vec<Value> = args
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(host_tool_descriptor)
        .collect();
    host_tools.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or("")
            .cmp(right["name"].as_str().unwrap_or(""))
    });
    for descriptor in host_tools {
        names.push(descriptor["name"].clone());
        tools.push(descriptor);
    }
    // As the 0.1.2 runner did, a later tool replaces an earlier one with the same name (the public
    // agent APIs still reject duplicates in agent.request.plan).
    let mut seen = std::collections::HashSet::new();
    let mut tools: Vec<Value> = tools
        .into_iter()
        .rev()
        .filter(|tool| {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            name.is_empty() || seen.insert(name.to_string())
        })
        .collect();
    tools.reverse();
    request.insert("tools".into(), Value::Array(tools));
    request.retain(|key, value| !value.is_null() || key == "instructions");
    // The warnings always come back (an empty array when there are none): the host passes them on in its run
    // request as `host_warnings` and Rust returns them as `warnings` on the run result.
    Ok(
        json!({"request": request, "host_model": host_model, "tool_names": names, "warnings": warnings}),
    )
}

/// The top-level fields of `config` whose JSON type the `agent.run` request schema does not allow.
fn wrong_typed_fields(config: &Map<String, Value>) -> Vec<String> {
    let properties =
        &super::abi_operation_schemas()["operations"]["agent.run"]["request_schema"]["properties"];
    // The run itself reports these with their own configuration error codes, as 0.1.2 did.
    const RUN_VALIDATED: &[&str] = &["guardrails", "structured_output_schema"];
    let mut wrong: Vec<String> = config
        .iter()
        .filter(|(key, _)| !RUN_VALIDATED.contains(&key.as_str()))
        .filter(|(key, value)| {
            let allowed: Vec<&str> = match &properties[key.as_str()]["type"] {
                Value::String(kind) => vec![kind.as_str()],
                Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
                _ => return false,
            };
            !allowed.iter().any(|kind| match *kind {
                "null" => value.is_null(),
                "boolean" => value.is_boolean(),
                "string" => value.is_string(),
                "array" => value.is_array(),
                "object" => value.is_object(),
                "number" => value.is_number(),
                "integer" => value.is_i64() || value.is_u64(),
                _ => true,
            })
        })
        .map(|(key, _)| key.clone())
        .collect();
    wrong.sort();
    wrong
}

#[cfg(test)]
mod tests {
    use super::super::ish_invoke_json;
    use super::{host_tool_descriptor, prepare, resolve_host_model_config};
    use serde_json::{json, Value};

    fn call(op: &str, args: Value) -> Result<Value, String> {
        let response: Value =
            serde_json::from_str(&ish_invoke_json(op, &args.to_string())).unwrap();
        if response["ok"] == json!(true) {
            Ok(response["data"].clone())
        } else {
            Err(response["error"].as_str().unwrap_or("").to_string())
        }
    }

    #[test]
    fn a_later_host_tool_replaces_an_earlier_one_with_the_same_name() {
        let prepared = prepare(&json!({"tools": [
            {"name": "t", "description": "first"},
            {"name": "u", "description": "other"},
            {"name": "t", "description": "second"}
        ]}))
        .unwrap();
        let tools = prepared["request"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "t");
        assert_eq!(tools[0]["description"], "second");
        assert_eq!(tools[1]["name"], "u");
        // The host's primitives are in Rust's order: sorted by name.
        assert_eq!(prepared["tool_names"], json!(["t", "t", "u"]));
    }

    #[test]
    fn config_text_with_a_wrong_typed_field_configures_nothing_and_warns() {
        let prepared = prepare(&json!({
            "config_text": r#"{"max_turns": "x", "temperature": 0.1, "name": 3}"#
        }))
        .unwrap();
        assert_eq!(prepared["request"]["temperature"], Value::Null);
        assert_eq!(prepared["request"]["max_turns"], Value::Null);
        assert_eq!(
            prepared["warnings"],
            json!(["config_text was ignored: max_turns, name have the wrong JSON type"])
        );
        let ok =
            prepare(&json!({"config_text": r#"{"max_turns": 3, "temperature": 0.1}"#})).unwrap();
        assert_eq!(ok["request"]["max_turns"], 3);
        // Without warnings the member is still there, empty.
        assert_eq!(ok["warnings"], json!([]));
    }

    #[test]
    fn config_text_that_is_not_a_json_object_configures_nothing() {
        for (text, max_turns) in [
            ("{bad", Value::Null),
            ("[1]", Value::Null),
            (r#"{"max_turns": 4}"#, json!(4)),
        ] {
            let prepared = prepare(&json!({ "config_text": text })).unwrap();
            assert_eq!(prepared["request"]["max_turns"], max_turns, "{text}");
        }
    }

    #[test]
    fn model_config_decides_rust_or_host_model() {
        let single = json!({"provider": "openai_chat", "model": "m"});
        assert_eq!(
            resolved(Some(&single), Some(&json!(7.5))),
            Some(json!({"provider": "openai_chat", "model": "m", "timeout": 7.5}))
        );
        assert_eq!(
            resolved(Some(&json!({})), Some(&json!(4))),
            Some(json!({"timeout": 4}))
        );
        let cascade = json!({"providers": [{"model": "a", "timeout": 120.0}]});
        assert_eq!(
            resolved(Some(&cascade), Some(&json!(4.0))),
            Some(cascade.clone())
        );
        assert_eq!(resolved(Some(&json!({"provider": "custom"})), None), None);
        assert_eq!(
            resolved(Some(&json!("anthropic:claude-x")), None),
            Some(json!({"name": "claude-x", "provider": "anthropic"}))
        );
        assert_eq!(resolved(Some(&json!({"providers": []})), None), None);
        assert_eq!(resolved(None, Some(&json!(1.0))), None);
        assert_eq!(
            resolved(Some(&json!("gpt-4o-mini")), Some(&json!(3))),
            Some(json!({"name": "gpt-4o-mini", "timeout": 3}))
        );
        assert_eq!(resolved(Some(&json!("")), None), None);
        // what names no model is refused in the words of `agent.run`'s `model`
        for name in ["anthropic:", "openai: ", " "] {
            let refused = prepare(&json!({"model_config": name})).unwrap_err();
            let run = super::super::normalize_agent_request(&json!({"model": name}));
            assert_eq!(refused, run.unwrap_err(), "{name:?}");
        }
        // every string that names a model is still taken
        for name in ["m", "llama3:8b", "openai:m", "openai_chat:m", "gemini:m"] {
            assert!(resolved(Some(&json!(name)), None).is_some(), "{name}");
        }
        assert!(resolved(Some(&json!("openai_responses:m")), None).is_some());
    }

    fn resolved(config: Option<&Value>, timeout: Option<&Value>) -> Option<Value> {
        resolve_host_model_config(config, timeout).unwrap()
    }

    #[test]
    fn tool_descriptor_defaults_and_schema_selection() {
        assert_eq!(
            host_tool_descriptor(
                &json!({"name": "", "description": null, "requires_approval": 1,
                "openai_tool": {"function": {"parameters": {"type": "object"}}},
                "parameters_schema": {"ignored": true}, "secret_inputs": ["a"], "read_only": null, "staged": true})
            ),
            json!({"name": "unnamed_tool", "description": "", "parameters": {"type": "object"},
                "requires_approval": true, "secret_inputs": ["a"], "staged": true})
        );
        assert_eq!(
            host_tool_descriptor(&json!({"name": "t", "parameters_schema": {"type": "object"}})),
            json!({"name": "t", "description": "", "parameters": {"type": "object"}, "requires_approval": false})
        );
        // an OpenAI form without parameters wins over the parameters schema
        assert_eq!(
            host_tool_descriptor(
                &json!({"name": "t", "openai_tool": {}, "parameters_schema": {"type": "object"}})
            ),
            json!({"name": "t", "description": "", "requires_approval": false})
        );
    }

    #[test]
    fn prepare_builds_the_agent_run_request() {
        let r = call(
            "agent.host_runner.prepare",
            json!({
                "config": {"instructions": null, "tools": [{"name": "base"}], "drop": null},
                "model_config": {"provider": "custom"},
                "host_model_provider": true, "host_model_options": {"temperature": 0},
                "max_turns": 3, "artifact_barrier": true, "max_artifact_retries": 2,
                "handles": {"secret_masker_handle": "m1", "context_handle": null},
                "speculative_draft_model": true,
                "tools": [{"name": "lookup"}],
            }),
        )
        .unwrap();
        assert_eq!(r["host_model"], true);
        assert_eq!(r["tool_names"], json!(["lookup"]));
        assert_eq!(
            r["request"],
            json!({
                "instructions": null, "model_config": {"temperature": 0}, "max_turns": 3, "artifact_barrier": true,
                "expected_artifacts": [], "max_artifact_retries": 2, "secret_masker_handle": "m1",
                "speculative_draft_model": {"host": true},
                "tools": [{"name": "base"}, {"name": "lookup", "description": "", "requires_approval": false}],
            })
        );
        let rust = call(
            "agent.host_runner.prepare",
            json!({"model_config": {"provider": "anthropic"}, "model_timeout_override": 2}),
        )
        .unwrap();
        assert_eq!(rust["host_model"], false);
        assert_eq!(
            rust["request"]["model_config"],
            json!({"provider": "anthropic", "timeout": 2})
        );
        assert_eq!(rust["request"]["artifact_barrier"], false);
        for bad in [json!(0), json!(true), json!("nan")] {
            assert_eq!(
                call(
                    "agent.host_runner.prepare",
                    json!({"model_timeout_override": bad})
                )
                .unwrap_err(),
                "timeout must be a positive finite number"
            );
        }
        assert!(call(
            "agent.host_runner.prepare",
            json!({"handles": {"other": "x"}})
        )
        .is_err());
    }

    #[test]
    fn host_primitives_are_sorted_and_a_policy_engine_supersedes_the_data_policy_handle() {
        let prepared = prepare(&json!({
            "tools": [{"name": "zeta"}, {"name": "alpha"}, {"name": "mid"}],
            "handles": {"data_policy_handle": "dp1", "secret_masker_handle": "m1"},
            "has_policy_engine": true,
        }))
        .unwrap();
        assert_eq!(prepared["tool_names"], json!(["alpha", "mid", "zeta"]));
        let request = &prepared["request"];
        assert!(request.get("data_policy_handle").is_none());
        assert_eq!(request["secret_masker_handle"], "m1");
        let names: Vec<&str> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
        // Without a policy engine the handle is sent.
        let prepared = prepare(&json!({
            "handles": {"data_policy_handle": "dp1"}, "has_policy_engine": false
        }))
        .unwrap();
        assert_eq!(prepared["request"]["data_policy_handle"], "dp1");
    }
}

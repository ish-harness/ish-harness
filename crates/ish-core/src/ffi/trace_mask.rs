//! What the ABI traces write of a request and of an answer: the names of every secret member and none of its values,
//! as the debug text of a value does. A member is secret where the schema of its operation marks it `x-ish-secret`.

use super::extra_members::resolve;
use serde_json::{Map, Value};

/// The members whose value is a model configuration, or a list of them.
const MODELS: [&str; 5] = [
    "model",
    "model_config",
    "speculative_draft_model",
    "providers",
    "config",
];

/// The members whose value is the definition of an agent, or a list of them.
const DEFINITIONS: [&str; 6] = [
    "agent",
    "definition",
    "options",
    "request",
    "layers",
    "subagents",
];

/// The line the trace writes for the request `payload` of `op`. A text that is no JSON is not written: nothing says
/// which part of it is a secret.
pub(super) fn request(op: &str, payload: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(payload) else {
        return Value::from(HIDDEN).to_string();
    };
    let operations = &super::abi_operation_schemas()["operations"];
    let schema = &operations[op.trim_start_matches("~core:")]["request_schema"];
    members(schema, schema, &mut value, 0);
    value.to_string()
}

/// The line the response trace writes for the answer of `op`: its data, against the response schema.
pub(super) fn response(op: &str, envelope: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(envelope) else {
        return Value::from(HIDDEN).to_string();
    };
    let operations = &super::abi_operation_schemas()["operations"];
    let schema = &operations[op.trim_start_matches("~core:")]["response_schema"];
    if let Some(data) = value.get_mut("data") {
        members(schema, schema, data, 0);
    }
    value.to_string()
}

const HIDDEN: &str = "<redacted>";

fn hide(value: &mut Value) {
    match value {
        Value::Object(members) => members.values_mut().for_each(hide),
        Value::Array(items) => items.iter_mut().for_each(hide),
        Value::Null => {}
        scalar => *scalar = Value::from(HIDDEN),
    }
}

/// `value`, the member `name` of a request, against its `schema`.
fn member(root: &Value, schema: &Value, name: &str, value: &mut Value, depth: usize) {
    let marked = |node: &Value| node.get("x-ish-secret") == Some(&Value::Bool(true));
    let secret = marked(schema) || marked(resolve(root, schema));
    let structured = matches!(value, Value::Object(_) | Value::Array(_));
    // A string as a model is its name, which is shown.
    let model_name = value.is_string() && matches!(name, "model" | "speculative_draft_model");
    // A secret member that is an agent or a model is judged member by member, by what a run declares of one.
    let run = &super::abi_operation_schemas()["operations"]["agent.run"]["request_schema"];
    if secret && structured && MODELS.contains(&name) {
        model(run, value, depth);
    } else if secret && structured && DEFINITIONS.contains(&name) {
        definition(run, value, depth);
    } else if secret && !model_name && !(structured && holds_secret(root, schema, 0)) {
        match value {
            // where a request goes is no secret: what its path, query and user name may hold is
            Value::String(url) if name.ends_with("url") => {
                *url = ish_data_plane::http_wire::redact_url_to_origin(url)
            }
            // as long as the schema wants it, so a traced answer still holds its schema
            Value::String(text) => {
                let least = resolve(root, schema)["minLength"].as_u64().unwrap_or(0) as usize;
                *text = format!("{HIDDEN:*<least$}");
            }
            value => hide(value),
        }
    } else {
        members(root, schema, value, depth);
    }
}

fn model(run: &Value, value: &mut Value, depth: usize) {
    let schema = &run["$defs"]["ModelConfig"];
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| model(run, item, depth)),
        _ => members(run, schema, value, depth + 1),
    }
}

fn definition(run: &Value, value: &mut Value, depth: usize) {
    if depth > 32 {
        return hide(value);
    }
    match value {
        Value::Object(object) => {
            for (name, value) in object.iter_mut() {
                let structured = matches!(value, Value::Object(_) | Value::Array(_));
                if structured && MODELS.contains(&name.as_str()) {
                    model(run, value, depth + 1);
                } else if structured && DEFINITIONS.contains(&name.as_str()) {
                    definition(run, value, depth + 1);
                } else {
                    member(run, &run["properties"][name], name, value, depth + 1);
                }
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| definition(run, item, depth + 1)),
        _ => {}
    }
}

fn branches(node: &Value) -> impl Iterator<Item = &Value> {
    ["anyOf", "oneOf", "allOf"]
        .into_iter()
        .filter_map(|key| node.get(key).and_then(Value::as_array))
        .flatten()
}

/// The values under `value` that the typed members of `schema` name.
fn members(root: &Value, schema: &Value, value: &mut Value, depth: usize) {
    if depth > 32 {
        return hide(value);
    }
    let node = resolve(root, schema);
    for branch in branches(node) {
        member(root, branch, "", value, depth + 1);
    }
    match value {
        Value::Object(object) => {
            let properties = node.get("properties").and_then(Value::as_object);
            // What a model adds to its request bodies is no member of a schema: it is hidden wherever one is typed.
            if properties.is_some_and(is_model) {
                for name in ["extra", "extra_body"] {
                    if let Some(value) = object.get_mut(name) {
                        hide(value);
                    }
                }
            }
            let others = node.get("additionalProperties").filter(|v| v.is_object());
            for (name, value) in object.iter_mut() {
                let declared = properties.and_then(|declared: &Map<_, _>| declared.get(name));
                if let Some(schema) = declared.or(others) {
                    member(root, schema, name, value, depth + 1);
                }
            }
        }
        Value::Array(list) => {
            if let Some(items) = node.get("items") {
                list.iter_mut()
                    .for_each(|item| member(root, items, "", item, depth + 1));
            }
        }
        _ => {}
    }
}

/// Whether the members of an object are those of a model: an endpoint, and whose it is or which model is meant.
fn is_model(properties: &Map<String, Value>) -> bool {
    let has = |name: &str| properties.contains_key(name);
    has("base_url") && (has("provider") || has("model"))
}

/// Whether a typed member under `schema` is marked secret, so that a secret mark on `schema` says which.
fn holds_secret(root: &Value, schema: &Value, depth: usize) -> bool {
    if depth > 12 {
        return false;
    }
    let node = resolve(root, schema);
    let properties = node.get("properties").and_then(Value::as_object);
    let below = properties
        .into_iter()
        .flat_map(Map::values)
        .chain(node.get("items"));
    let mut below = below.chain(node.get("additionalProperties"));
    below.any(|child| {
        child.get("x-ish-secret") == Some(&Value::Bool(true))
            || holds_secret(root, child, depth + 1)
    }) || branches(node).any(|branch| holds_secret(root, branch, depth + 1))
}

/// A trace keeps the names of what a model adds to its request bodies (`extra`, `extra_body`) and none of the
/// values. `extra` is no member of a schema, so it is found by where a model configuration stands.
pub(super) fn model_body_members(op: &str, value: &mut Value) {
    // The members of `model.config` are those of a configuration itself, and so is what it answers.
    let configures = op.ends_with("model.config");
    if configures {
        if let Some(config) = value.pointer_mut("/data/config") {
            crate::models::extra::each_body_member(config, true, &mut hide);
        }
    }
    crate::models::extra::each_body_member(value, configures, &mut hide);
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    /// The line the trace file takes for a request.
    fn traced(op: &str, request: &Value) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace");
        super::super::trace_request_to(Some(&path), op, || request.to_string());
        std::fs::read_to_string(&path).unwrap()
    }

    #[test]
    fn a_trace_writes_no_key_and_no_header_value() {
        let request = json!({"prompt": "hi", "model_config": {"name": "m", "api_key": "sk-traced-key",
            "extra_headers": {"x-tenant": "traced-header"}}});
        let line = traced("model.generate", &request);
        assert!(!line.contains("sk-traced-key"), "{line}");
        assert!(!line.contains("traced-header"), "{line}");
        assert!(
            line.contains("x-tenant") && line.contains("\"name\":\"m\""),
            "{line}"
        );
    }

    /// The paths of the members of `schema` that are marked secret and hold no typed secret below them.
    fn leaves(root: &Value, schema: &Value, path: Vec<String>, out: &mut Vec<Vec<String>>) {
        if path.len() > 8 {
            return;
        }
        let node = super::resolve(root, schema);
        let marked = |node: &Value| node.get("x-ish-secret") == Some(&Value::Bool(true));
        if (marked(schema) || marked(node)) && !super::holds_secret(root, schema, 0) {
            return out.push(path);
        }
        for branch in super::branches(node) {
            leaves(root, branch, path.clone(), out);
        }
        for (name, property) in node["properties"].as_object().into_iter().flatten() {
            leaves(
                root,
                property,
                [path.clone(), vec![name.clone()]].concat(),
                out,
            );
        }
        if let Some(items) = node.get("items") {
            leaves(root, items, [path, vec!["[]".into()]].concat(), out);
        }
    }

    /// A message with a secret at `path`.
    fn nested(path: &[String]) -> Value {
        // A string as `model` is a model's name: the secrets of one are in its configuration.
        let secret = match path.last().map(String::as_str) {
            Some("model" | "speculative_draft_model") => json!({"api_key": "traced-secret"}),
            _ => json!("traced-secret"),
        };
        path.iter()
            .rev()
            .fold(secret, |inner, step| match step.as_str() {
                "[]" => json!([inner]),
                name => json!({ name: inner }),
            })
    }

    #[test]
    fn every_secret_member_of_every_request_is_hidden() {
        let operations = super::super::abi_operation_schemas()["operations"]
            .as_object()
            .unwrap();
        let mut seen = 0;
        for (op, entry) in operations {
            let schema = &entry["request_schema"];
            let mut paths = Vec::new();
            leaves(schema, schema, Vec::new(), &mut paths);
            for path in paths {
                let request = nested(&path);
                let line = traced(op, &request);
                assert!(!line.contains("traced-secret"), "{op} {path:?}: {line}");
                seen += 1;
            }
        }
        assert!(seen > 50, "{seen}");
    }

    #[test]
    fn the_secrets_of_a_definition_given_as_plain_json_are_hidden_and_its_names_kept() {
        let model =
            json!({"name": "shown-model", "api_key": "traced-1", "extra": {"a": "traced-2"}});
        let child = json!({"name": "shown-child", "model": model});
        let agent = json!({"model_config": {"providers": [model]}, "known_secrets": ["traced-3"],
            "mcp_servers": ["https://traced-4"], "subagents": [child]});
        for (op, request) in [
            ("session.start", json!({"agent": agent})),
            ("agent.options.validate", json!({"options": agent})),
            ("agent.run", agent.clone()),
            (
                "subagent.definition.normalize",
                json!({"definition": child}),
            ),
            ("model.cascade.normalize", json!({"providers": [model]})),
        ] {
            let line = traced(op, &request);
            assert!(!line.contains("traced-"), "{op}: {line}");
            assert!(line.contains("shown-"), "{op}: {line}");
        }
    }

    /// The line the response trace file takes for an answer.
    fn answered(op: &str, response: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace");
        super::super::trace_response_to(&path, op, response);
        std::fs::read_to_string(&path).unwrap()
    }

    #[test]
    fn every_secret_member_of_every_response_is_hidden() {
        let operations = super::super::abi_operation_schemas()["operations"]
            .as_object()
            .unwrap();
        let mut seen = 0;
        for (op, entry) in operations {
            let schema = &entry["response_schema"];
            let mut paths = Vec::new();
            leaves(schema, schema, Vec::new(), &mut paths);
            for path in paths {
                let response = json!({"ok": true, "data": nested(&path)});
                let line = answered(op, &response.to_string());
                assert!(!line.contains("traced-secret"), "{op} {path:?}: {line}");
                seen += 1;
            }
        }
        assert!(seen > 10, "{seen}");
    }

    #[test]
    fn what_an_operation_answers_with_is_traced_without_its_secrets() {
        let model = json!({"provider": "openai_chat", "name": "shown-model", "model": "shown-model",
            "base_url": "http://127.0.0.1:9/v1", "api_key": "traced-1", "extra_headers": {"x-shown": "traced-2"}});
        let flat = json!({"provider": "openai_chat", "model": "shown-model", "api_key": "traced-1",
            "extra_body": {"auth": "traced-8"}});
        // (`model.config` takes no `extra`)
        let mut provider = flat.clone();
        provider["extra"] = json!({"routing_secret": "traced-7"});
        let definition =
            json!({"name": "shown-child", "model": {"name": "shown-model", "api_key": "traced-1"}});
        let run = json!({"user_prompt": "shown", "model_config": {"name": "shown-model", "api_key": "traced-1"},
            "known_secrets": ["traced-3"]});
        for (op, request) in [
            ("model.config", flat.clone()),
            ("model.provider.normalize", provider),
            ("model.cascade.normalize", json!({"providers": [model]})),
            ("agent.request.compose", json!({"request": run})),
            ("agent.request.layer", json!({"layers": [run]})),
            (
                "subagent.definition.normalize",
                json!({"definition": definition}),
            ),
            (
                "otel.resolve_exporter",
                json!({"endpoint": "http://shown.invalid", "headers": {"x-shown": "traced-4"}}),
            ),
            (
                "server.validate_bind",
                json!({"host": "127.0.0.1", "port": 1, "webhook_url": "http://shown.invalid/traced-5?k=traced-6"}),
            ),
        ] {
            let response = crate::ffi::ish_invoke_json_from_host(op, &request.to_string());
            assert!(
                response.contains("traced-"),
                "{op} echoes nothing: {response}"
            );
            let line = answered(op, &response);
            assert!(!line.contains("traced-"), "{op}: {line}");
            assert!(line.contains("\"ok\":true"), "{op}: {line}");
            let line = traced(op, &request);
            assert!(!line.contains("traced-"), "{op}: {line}");
        }
    }

    /// The members that say a schema may type a model. Wider than [`super::is_model`] on purpose.
    const OF_A_MODEL: [&str; 7] = [
        "api_key",
        "base_url",
        "provider",
        "providers",
        "extra_headers",
        "extra_body",
        "reasoning_effort",
    ];

    /// What has some of those members and is no model configuration: it takes nothing for a request body.
    const NO_MODEL: [(&str, &str); 12] = [
        ("agent.run", ""),
        ("agent.run", "model_usages/[]"),
        ("agent.stream.result", "model_usages/[]"),
        ("model.cascade.normalize", ""),
        ("model.cascade.normalize", "data"),
        ("model.decide", "data"),
        ("model.generate", ""),
        ("model.generate", "data"),
        ("model.provider.resolve", "data"),
        ("otel.exporter.create", ""),
        ("otel.resolve_exporter", ""),
        ("remote_agent.run", ""),
    ];

    /// The paths of the objects under `schema` that declare a member of a model.
    fn models(root: &Value, schema: &Value, path: Vec<String>, out: &mut Vec<Vec<String>>) {
        if path.len() > 8 {
            return;
        }
        let node = super::resolve(root, schema);
        for branch in super::branches(node) {
            models(root, branch, path.clone(), out);
        }
        let properties = node["properties"].as_object();
        if properties.is_some_and(|all| OF_A_MODEL.iter().any(|name| all.contains_key(*name))) {
            out.push(path.clone());
        }
        for (name, property) in properties.into_iter().flatten() {
            let below = [path.clone(), vec![name.clone()]].concat();
            models(root, property, below, out);
        }
        for (key, step) in [("items", "[]"), ("additionalProperties", "*")] {
            if let Some(below) = node.get(key).filter(|below| below.is_object()) {
                models(root, below, [path.clone(), vec![step.into()]].concat(), out);
            }
        }
    }

    #[test]
    fn what_a_model_adds_is_hidden_wherever_a_schema_types_a_model() {
        let operations = super::super::abi_operation_schemas()["operations"]
            .as_object()
            .unwrap();
        let mut seen = 0;
        for (op, entry) in operations {
            for response in [false, true] {
                let key = ["request_schema", "response_schema"][usize::from(response)];
                let schema = &entry[key];
                let mut paths = Vec::new();
                models(schema, schema, Vec::new(), &mut paths);
                for path in paths {
                    let joined = path.join("/");
                    let listed = |at: &str| NO_MODEL.contains(&(op.as_str(), at));
                    // an answer's root is listed as `data`
                    if listed(match (response, joined.as_str()) {
                        (true, "") => "data",
                        _ => &joined,
                    }) {
                        continue;
                    }
                    let added =
                        json!({"extra": {"a": "traced-1"}, "extra_body": {"b": "traced-2"}});
                    let value = path
                        .iter()
                        .rev()
                        .fold(added, |inner, step| match step.as_str() {
                            "[]" => json!([inner]),
                            name => json!({ name: inner }),
                        });
                    let line = if response {
                        answered(op, &json!({"ok": true, "data": value}).to_string())
                    } else {
                        traced(op, &value)
                    };
                    assert!(!line.contains("traced-"), "{op} {key} {joined:?}: {line}");
                    seen += 1;
                }
            }
        }
        assert!(seen > 10, "{seen}");
    }

    #[test]
    fn a_hidden_text_is_as_long_as_its_schema_wants() {
        let response = json!({"ok": true, "data": {"admin_api_key": "traced-".repeat(8)}});
        let line = answered("control_plane.start", &response.to_string());
        assert!(!line.contains("traced-"), "{line}");
        assert!(
            line.contains(&format!("<redacted>{}\"", "*".repeat(22))),
            "{line}"
        );
    }

    #[test]
    fn a_secret_url_is_written_as_its_origin() {
        let request = json!({"url": "https://user:traced-1@host.example/traced-2?k=traced-3"});
        let line = traced("mcp.transport.start_http", &request);
        assert!(line.contains("https://host.example/…"), "{line}");
        assert!(!line.contains("traced-"), "{line}");
    }

    #[test]
    fn a_text_that_is_no_json_is_not_written() {
        assert_eq!(
            super::request("model.generate", "{\"api_key\": \"k"),
            "\"<redacted>\""
        );
    }
}

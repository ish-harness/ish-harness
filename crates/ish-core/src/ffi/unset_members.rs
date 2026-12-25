//! Unset optional members are absent on the wire.
//!
//! A response member that has no value is left out, not sent as `null`, unless the operation's response schema
//! lists it in `required` (a member that is required is never null). The schema decides at every level it describes; an object it does not describe (free-form
//! data a caller supplied, a tool result) is left exactly as it is.

use serde_json::Value;

/// Removes the null optional members the response schema of `op` describes from `data`.
pub(super) fn omit(op: &str, data: &mut Value) {
    let Some(schema) = super::abi_operation_schemas()
        .get("operations")
        .and_then(|operations| operations.get(op))
        .and_then(|entry| entry.get("response_schema"))
    else {
        return;
    };
    prune(data, &[schema], schema);
}

fn resolve<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix("#/"))
        .and_then(|path| path.split('/').try_fold(root, |node, step| node.get(step)))
        .unwrap_or(schema)
}

/// The schemas that can describe one value: the schema itself and its `anyOf`/`oneOf`/`allOf` branches.
fn branches<'a>(schemas: &[&'a Value], root: &'a Value, out: &mut Vec<&'a Value>) {
    for schema in schemas {
        let schema = resolve(schema, root);
        out.push(schema);
        for key in ["anyOf", "oneOf", "allOf"] {
            if let Some(list) = schema.get(key).and_then(Value::as_array) {
                let list: Vec<&Value> = list.iter().collect();
                branches(&list, root, out);
            }
        }
    }
}

fn prune(value: &mut Value, schemas: &[&Value], root: &Value) {
    // Only an object or a list has anything to remove: no schema is read for a scalar.
    if !matches!(value, Value::Object(_) | Value::Array(_)) {
        return;
    }
    let mut all = Vec::new();
    branches(schemas, root, &mut all);
    match value {
        Value::Object(map) => {
            let described = |name: &str| {
                all.iter()
                    .any(|schema| schema.get("properties").and_then(|p| p.get(name)).is_some())
            };
            let required = |name: &str| {
                all.iter().any(|schema| {
                    schema
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|names| names.iter().any(|n| n == name))
                })
            };
            map.retain(|name, member| !(member.is_null() && described(name) && !required(name)));
            for (name, member) in map.iter_mut() {
                if !matches!(member, Value::Object(_) | Value::Array(_)) {
                    continue;
                }
                let subs: Vec<&Value> = all
                    .iter()
                    .filter_map(|schema| {
                        schema.get("properties").and_then(|p| p.get(name.as_str()))
                    })
                    .collect();
                if !subs.is_empty() {
                    prune(member, &subs, root);
                }
            }
        }
        Value::Array(items) => {
            let subs: Vec<&Value> = all
                .iter()
                .filter_map(|schema| schema.get("items"))
                .collect();
            if !subs.is_empty() {
                for item in items {
                    prune(item, &subs, root);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unset_optional_members_are_absent_and_required_nulls_stay() {
        // approval.actions.index: a miss has no index.
        let mut miss = json!({"index": null});
        omit("approval.actions.index", &mut miss);
        assert_eq!(miss, json!({}));
        let mut hit = json!({"index": 2});
        omit("approval.actions.index", &mut hit);
        assert_eq!(hit, json!({"index": 2}));
        // An empty mailbox has no message: the member is absent, as for every unset member.
        let mut empty = json!({"message": null});
        omit("events.mailbox.pop", &mut empty);
        assert_eq!(empty, json!({}));
        // A step result that is not there has no step.
        let mut missing = json!({"step": null});
        omit("persistence.step.result", &mut missing);
        assert_eq!(missing, json!({}));
    }

    #[test]
    fn the_schema_decides_and_free_form_data_is_untouched() {
        let root = json!({
            "$defs": {"Inner": {"type": "object", "properties": {"a": {"type": ["string", "null"]},
                                                                 "keep": {"type": ["string", "null"]}},
                                 "required": ["keep"]}},
            "type": "object",
            "properties": {"inner": {"$ref": "#/$defs/Inner"},
                           "list": {"type": "array", "items": {"$ref": "#/$defs/Inner"}},
                           "free": {"type": "object"}}
        });
        let mut value = json!({"inner": {"a": null, "keep": null},
                               "list": [{"a": null, "keep": null}],
                               "free": {"x": null}, "unknown": null});
        prune(&mut value, &[&root], &root);
        assert_eq!(
            value,
            json!({"inner": {"keep": null}, "list": [{"keep": null}],
                   "free": {"x": null}, "unknown": null})
        );
    }

    #[test]
    fn a_free_form_member_keeps_its_nested_nulls() {
        // persistence.snapshot.get answers its payload as it was saved; nulls inside it are data.
        let mut value = json!({"payload": {"a": null, "b": {"c": null}, "d": [null, {"e": null}]},
                               "revision": null});
        omit("persistence.snapshot.get", &mut value);
        assert_eq!(
            value,
            json!({"payload": {"a": null, "b": {"c": null}, "d": [null, {"e": null}]}})
        );
        let mut step = json!({"status": "ok", "output": {"x": null}, "snapshot_id": null});
        omit("workflow.run_step", &mut step);
        assert_eq!(step, json!({"status": "ok", "output": {"x": null}}));
    }
}

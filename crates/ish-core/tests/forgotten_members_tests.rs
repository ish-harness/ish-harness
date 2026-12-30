//! A member of a nested value that names something (`filled` in the catalogue) is refused when it is left out or is
//! "", at every place a request takes it, in the words of a required member of the request itself.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};

use serde_json::{json, Map, Value};

const CATALOGUE: &str = include_str!("../schemas/wire-types.json");
const REQUESTS: &str = include_str!("../schemas/request-types.json");

/// What makes an object the variant of a union it is read as.
fn marks(variant: &str) -> Value {
    match variant {
        "TextPart" => json!({"type": "text"}),
        "ImagePart" => json!({"type": "image"}),
        "ReasoningPart" => json!({"type": "reasoning"}),
        "ConditionAll" => json!({"all": []}),
        "ConditionAny" => json!({"any": []}),
        "ConditionUnary" => json!({"op": "exists"}),
        "ConditionCompare" => json!({"op": "eq", "value": 1}),
        _ => json!({}),
    }
}

enum Step {
    /// The member, and the other members of its object that must be filled for the walk to reach it.
    Member(String, Vec<String>),
    Item,
    Value,
    Marked(&'static str, Value),
}

/// Each filled member, with the steps to its object, its name and the other filled members of that object.
type Places = BTreeMap<String, (Vec<Step>, (String, Vec<String>))>;

/// The places of the filled members below a request.
fn places<'a>(
    types: &'a Value,
    name: &'a str,
    steps: &mut Vec<Step>,
    seen: &mut Vec<&'a str>,
    found: &mut Places,
) {
    if seen.contains(&name) {
        return;
    }
    seen.push(name);
    let shape = &types[name];
    for variant in shape["variants"].as_array().into_iter().flatten() {
        let variant = variant.as_str().unwrap();
        // A variant of a union a request type does not list here has nothing filled below it.
        steps.push(Step::Marked("", marks(variant)));
        places(types, variant, steps, seen, found);
        steps.pop();
    }
    for (key, field) in shape["fields"].as_object().into_iter().flatten() {
        let nested = steps.iter().any(|step| !matches!(step, Step::Marked(..)));
        if nested && field["filled"] == true {
            found
                .entry(format!("{name}.{key}"))
                .or_insert_with(|| (copy(steps), (key.clone(), filled_beside(shape, key))));
        }
        let mut reference = &field["type"];
        let mut inner = vec![Step::Member(key.clone(), filled_beside(shape, key))];
        while reference["k"] == "list" || reference["k"] == "map" {
            inner.push(if reference["k"] == "list" {
                Step::Item
            } else {
                Step::Value
            });
            reference = &reference["of"];
        }
        if let Some(of) = reference["name"]
            .as_str()
            .filter(|_| reference["k"] == "type")
        {
            let added = inner.len();
            steps.append(&mut inner);
            places(types, of, steps, seen, found);
            steps.truncate(steps.len() - added);
        }
    }
    seen.pop();
}

fn copy(steps: &[Step]) -> Vec<Step> {
    steps
        .iter()
        .map(|step| match step {
            Step::Member(key, beside) => Step::Member(key.clone(), beside.clone()),
            Step::Item => Step::Item,
            Step::Value => Step::Value,
            Step::Marked(name, marks) => Step::Marked(name, marks.clone()),
        })
        .collect()
}

fn filled_beside(shape: &Value, member: &str) -> Vec<String> {
    shape["fields"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(other, field)| *other != member && field["filled"] == true)
        .map(|(other, _)| other.clone())
        .collect()
}

/// The request that has `leaf` at the end of `steps`, and the path that names it.
fn around(steps: &[Step], leaf: Map<String, Value>) -> (Value, String) {
    let mut value = Value::Object(leaf);
    let mut path = String::new();
    for step in steps.iter().rev() {
        match step {
            Step::Member(key, beside) => {
                value = json!({key.as_str(): value});
                for other in beside {
                    value[other] = json!("x");
                }
                path = format!(".{key}{path}");
            }
            Step::Item => {
                value = json!([value]);
                path = format!("[0]{path}");
            }
            Step::Value => {
                value = json!({"k": value});
                path = format!("{{}}{path}");
            }
            Step::Marked(_, marks) => {
                for (key, mark) in marks.as_object().unwrap() {
                    value
                        .as_object_mut()
                        .unwrap()
                        .entry(key.clone())
                        .or_insert_with(|| mark.clone());
                }
            }
        }
    }
    (value, path.trim_start_matches('.').to_owned())
}

fn answer(operation: &str, request: &Value) -> Value {
    let operation = CString::new(operation).unwrap();
    let request = CString::new(request.to_string()).unwrap();
    let raw = unsafe { ish_core::ffi::ish_ffi_call(operation.as_ptr(), request.as_ptr()) };
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { ish_core::ffi::ish_ffi_free(raw) };
    serde_json::from_str(&text).unwrap()
}

#[test]
fn every_filled_member_is_refused_when_it_is_left_out_or_empty() {
    let types: Value = serde_json::from_str(CATALOGUE).unwrap();
    let types = types.get("types").unwrap_or(&types);
    let requests: Value = serde_json::from_str(REQUESTS).unwrap();
    let mut found = BTreeMap::new();
    let mut operations = BTreeMap::new();
    for (operation, root) in requests.as_object().unwrap() {
        // The other entry points are no operation of `ish_ffi_call`; their types are read by the same walk.
        let Some(root) = root.as_str().filter(|_| !operation.starts_with("ish_ffi_")) else {
            continue;
        };
        let mut of_this = BTreeMap::new();
        places(types, root, &mut Vec::new(), &mut Vec::new(), &mut of_this);
        for (member, place) in of_this {
            operations
                .entry(member.clone())
                .or_insert_with(|| operation.clone());
            found.entry(member).or_insert(place);
        }
    }
    assert!(found.len() >= 34, "{:?}", found.keys());
    let mut failures = Vec::new();
    for (member, (steps, (key, beside))) in &found {
        let operation = &operations[member];
        for given in [None, Some(json!(""))] {
            // The other filled members of the object are there, so that this one is what is missing.
            let mut leaf: Map<String, Value> = beside
                .iter()
                .map(|other| (other.clone(), json!("x")))
                .collect();
            leaf.extend(given.into_iter().map(|value| (key.clone(), value)));
            let (request, path) = around(steps, leaf);
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            let got = answer(operation, &request);
            let expected = format!("{operation} requires {path}");
            if got["code"] != "invalid_argument" || got["error"] != expected.as_str() {
                failures.push(format!("{member}: {request}: {got}"));
            }
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn an_empty_value_and_an_echoed_one_are_taken() {
    // FileEdit.new_string: "" removes the text. PendingAction.name: what the model gave is handed back.
    for (operation, request) in [
        (
            "sandbox.edit",
            json!({"handle": "h", "path": "a", "edits": [{"old_string": "a", "new_string": ""}]}),
        ),
        (
            "approval.actions.index",
            json!({"tool_name": "t", "arguments": {}, "approved_actions": [{"id": "1", "name": "", "arguments": {}}]}),
        ),
    ] {
        let got = answer(operation, &request);
        let error = got["error"].as_str().unwrap_or_default();
        assert!(!error.contains(" requires "), "{operation}: {got}");
    }
}

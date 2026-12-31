// Selection of JSON members from a host's reflected Go type graph.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "!#$%&()*+-./:;<=>?@[]^_{|}~ ".contains(c))
}

#[derive(Clone)]
struct Candidate {
    name: String,
    index: Vec<usize>,
    options: String,
    tagged: bool,
}

pub(super) fn select(input: Value) -> Result<Value, String> {
    let graph = input["types"].as_array().ok_or("missing type graph")?;
    let mut level = vec![(0usize, Vec::<usize>::new(), 1usize)];
    let mut visited = HashSet::new();
    let mut fields = Vec::new();
    while !level.is_empty() {
        let mut next: Vec<(usize, Vec<usize>, usize)> = Vec::new();
        let mut positions = HashMap::new();
        for (owner, path, count) in level {
            if !visited.insert(owner) {
                continue;
            }
            let members = graph
                .get(owner)
                .and_then(Value::as_array)
                .ok_or("invalid type index")?;
            for (index, field) in members.iter().enumerate() {
                let child = field["child"].as_u64().map(|n| n as usize);
                let anonymous = field["anonymous"] == true;
                let tag = field["tag"].as_str().ok_or("missing tag")?;
                if tag == "-" || (field["exported"] != true && !(anonymous && child.is_some())) {
                    continue;
                }
                let (name, options) = tag.split_once(',').unwrap_or((tag, ""));
                let named = valid_name(name);
                let mut at = path.clone();
                at.push(index);
                if anonymous && !named {
                    if let Some(child) = child {
                        if let Some(position) = positions.get(&child).copied() {
                            let entry: &mut (usize, Vec<usize>, usize) = &mut next[position];
                            entry.2 += 1;
                        } else {
                            positions.insert(child, next.len());
                            next.push((child, at, 1));
                        }
                        continue;
                    }
                }
                let name = if named {
                    name
                } else {
                    field["name"].as_str().ok_or("missing field name")?
                };
                let candidate = Candidate {
                    name: name.into(),
                    index: at,
                    options: options.into(),
                    tagged: named,
                };
                fields.push(candidate.clone());
                if count > 1 {
                    fields.push(candidate);
                }
            }
        }
        level = next;
    }
    let mut best: BTreeMap<String, (usize, bool, Candidate)> = BTreeMap::new();
    for field in fields {
        let rank = field.index.len() * 2 + usize::from(!field.tagged);
        match best.get_mut(&field.name) {
            Some((old, shared, _)) if *old == rank => *shared = true,
            Some((old, _, _)) if *old < rank => {}
            _ => {
                best.insert(field.name.clone(), (rank, false, field));
            }
        }
    }
    let mut fields: Vec<_> = best
        .into_values()
        .filter(|(_, shared, _)| !shared)
        .map(|(_, _, field)| field)
        .collect();
    fields.sort_by(|a, b| {
        a.index
            .len()
            .cmp(&b.index.len())
            .then_with(|| a.index.cmp(&b.index))
    });
    Ok(json!(fields.into_iter().map(|field| json!({
        "name": field.name, "index": field.index, "options": field.options, "tagged": field.tagged,
        // whether the host is to ask the member's own `IsZero`: only for a tag that goes by it
        "zero": field.options.split(',').any(|option| option == "omitzero")
    })).collect::<Vec<_>>()))
}

/// What is done with each member of a request's structs, in one answer: `action` is `value`, `null` or `omit`, and
/// `quote` says the value is written inside a string. A member with `presence` is one of the SDK's own types, sent by the
/// presence rules; any other is a caller's, left out by its tag alone.
pub(super) fn members(input: Value) -> Result<Value, String> {
    let members = input.as_array().ok_or("missing members")?;
    members
        .iter()
        .map(|member| {
            let plan = disposition(member)?;
            let kept = plan["omit"] != true;
            let action = match &member["presence"] {
                Value::Null if kept => "value",
                Value::Null => "omit",
                presence => {
                    let mut facts = presence.clone();
                    facts["set"] = json!(kept);
                    super::super::c_api::presence_action(&facts)
                }
            };
            Ok(json!({"action": action, "quote": plan["quote"]}))
        })
        .collect::<Result<Vec<_>, String>>()
        .map(Value::Array)
}

/// Decide Go JSON field options from reflected facts.
fn disposition(input: &Value) -> Result<Value, String> {
    let options = input["options"].as_str().ok_or("missing options")?;
    let has = |name| options.split(',').any(|part| part == name);
    let kind = input["kind"].as_str().ok_or("missing kind")?;
    let empty = match kind {
        "array" | "map" | "slice" | "string" => input["empty"] == true,
        "struct" | "func" | "chan" | "complex64" | "complex128" | "unsafe.Pointer" => false,
        _ => input["is_zero"] == true,
    };
    let quote_kind = input["quote_kind"].as_str().ok_or("missing quote kind")?;
    let quotable = matches!(
        quote_kind,
        "bool"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "float32"
            | "float64"
            | "string"
    ) && input["own_writer"] != true
        && !input["float_source"].as_str().is_some_and(|source|
            source.parse::<f64>().ok().and_then(super::super::non_finite::marker).is_some())
        && input["non_finite"] != true;
    Ok(json!({"omit": (has("omitempty") && empty) || (has("omitzero") && input["zero"] == true),
        "quote": has("string") && quotable}))
}

#[cfg(test)]
mod tests {
    use super::select;
    use serde_json::json;

    #[test]
    fn field_options_are_decided_from_host_facts() {
        let facts = json!({"options":"omitempty,omitzero,string",
            "kind":"string","empty":true,"is_zero":false,"zero":false,
            "quote_kind":"string","own_writer":false,"non_finite":false});
        let plan = super::disposition(&facts).unwrap();
        assert_eq!(plan, json!({"omit":true,"quote":true}));
        // the same member of one of the SDK's types that was read as null is sent as null
        let mut own = facts.clone();
        own["presence"] = json!({"generated": true, "typed_nil": false, "null": true});
        assert_eq!(
            super::members(json!([facts, own])).unwrap(),
            json!([{"action":"omit","quote":true}, {"action":"null","quote":true}])
        );
    }

    #[test]
    fn embedded_conflicts_and_tag_precedence() {
        let graph = json!({"types":[
            [{"name":"A","exported":true,"anonymous":true,"child":1,"tag":""},
             {"name":"B","exported":true,"anonymous":true,"child":2,"tag":""}],
            [{"name":"X","exported":true,"tag":""},{"name":"Y","exported":true,"tag":"y"}],
            [{"name":"X","exported":true,"tag":""},{"name":"Z","exported":true,"tag":"Y"}]
        ]});
        let fields = select(graph).unwrap();
        assert_eq!(fields.as_array().unwrap().len(), 2);
        assert_eq!(fields[0]["name"], "y");
        assert_eq!(fields[1]["index"], json!([1, 1]));
    }
}

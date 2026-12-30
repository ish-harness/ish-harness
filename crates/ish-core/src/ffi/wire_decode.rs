//! `WireDecode`: one answer for a whole response. Rust checks the value against its type as `HostWireShape` does and
//! returns it with a plan of what the host builds, so a host asks nothing about the values inside.
//!
//! The type is a catalogue reference. A plan is null where the value is used as it is; otherwise `t` says what to
//! build: `bytes` (base64 text), `list` (`i`: the plan of each item) or `map` (`m`: the plans by key) with something
//! to build inside, or `record` (`k` known, `h` hidden, `x` unknown and `n` null members, `f` the plans of members,
//! `v` the variant of a union). A host whose untyped numbers lose precision asks for `numbers`: each number in an
//! untyped member is then planned as `int` (fits in 64 bits), `big` or `float`, with lists and maps around them.
//!
//! A host that cannot carry a plan beside the value asks for `"tag": "unions"` or `"records"`: each union object, or
//! each record, then holds a host record `[1e+9990, variant, unknown members, null members]`, which no value from a
//! caller can be taken for. "unions" leaves alone an object that has a member of the record's name; "records" keeps that
//! member as a fifth part.

use super::host_wire::{HOST_RECORD, HOST_RECORD_MARK};
use super::host_wire_shape::{catalogue, host_ref, walk_ref, Direction, Fault};
use serde_json::{json, Map, Number, Value};

/// Which objects of the answer hold their part of the plan.
#[derive(Clone, Copy, PartialEq)]
enum Tag {
    None,
    Unions,
    Records,
}

/// What the host asked to be told.
#[derive(Clone, Copy)]
struct Asked {
    tag: Tag,
    numbers: bool,
}

fn tagged(value: &mut Value, plan: &Value) {
    let Some(members) = value.as_object_mut() else {
        return;
    };
    let mark = serde_json::from_str(HOST_RECORD_MARK).unwrap_or(Value::Null);
    let mut record = vec![
        mark,
        plan["v"].clone(),
        plan["x"].clone(),
        plan["n"].clone(),
    ];
    record.extend(members.get(HOST_RECORD).cloned());
    members.insert(HOST_RECORD.to_owned(), Value::Array(record));
}

fn record(
    fields: &Map<String, Value>,
    value: &mut Value,
    asked: Asked,
    own: bool,
    sends: bool,
) -> Result<Value, Fault> {
    let (mut known, mut hidden, mut unknown, mut nulls) = (vec![], vec![], vec![], vec![]);
    let mut plans = Map::new();
    for (key, item) in value.as_object_mut().into_iter().flatten() {
        let Some(field) = fields.get(key) else {
            // `extra` of a type the caller sends is that member; every other name the type lacks stays unknown, is
            // written back beside the members and is refused there
            let member = sends && key == "extra" && (item.is_object() || item.is_null());
            if member { &mut known } else { &mut unknown }.push(key.clone());
            let inner = untyped(item, asked.numbers)?;
            if !inner.is_null() {
                plans.insert(key.clone(), inner);
            }
            continue;
        };
        if item.is_null() {
            nulls.push(key.clone());
        }
        if field["hidden"] == true {
            hidden.push(key.clone());
            continue;
        }
        known.push(key.clone());
        let inner = plan(&field["type"], item, asked)?;
        if !inner.is_null() {
            plans.insert(key.clone(), inner);
        }
    }
    let out = json!({"t": "record", "k": known, "h": hidden, "x": unknown, "n": nulls, "f": plans});
    if own && asked.tag == Tag::Records {
        tagged(value, &out);
    }
    Ok(out)
}

fn named(name: &str, value: &mut Value, asked: Asked) -> Result<Value, Fault> {
    let shape = &catalogue()[name];
    if shape["kind"] == "enum" {
        return Ok(Value::Null);
    }
    let union = shape["kind"] == "union";
    let chosen = if union {
        super::c_api::union_variant(name, value).map_err(|_| "no variant matches")?
    } else {
        name
    };
    let fields = catalogue()[chosen]["fields"]
        .as_object()
        .ok_or("unknown wire type")?;
    // a union record is tagged here, once its variant is known
    let sends = catalogue()[chosen]["open"] == true && catalogue()[chosen]["keep"] != true;
    let mut out = record(fields, value, asked, !union, sends)?;
    if union {
        out["v"] = Value::from(chosen);
        if asked.tag == Tag::Records
            || (asked.tag == Tag::Unions && value.get(HOST_RECORD).is_none())
        {
            tagged(value, &out);
        }
    }
    Ok(out)
}

/// The plan of a list's items: null when none has one.
fn items<'a>(
    values: impl Iterator<Item = &'a mut Value>,
    one: impl Fn(&mut Value) -> Result<Value, Fault>,
) -> Result<Value, Fault> {
    let plans = values.map(one).collect::<Result<Vec<_>, _>>()?;
    Ok(if plans.iter().all(Value::is_null) {
        Value::Null
    } else {
        json!({"t": "list", "i": plans})
    })
}

/// The plan of a map's members: null when none has one.
fn members<'a>(
    values: impl Iterator<Item = (&'a String, &'a mut Value)>,
    one: impl Fn(&mut Value) -> Result<Value, Fault>,
) -> Result<Value, Fault> {
    let mut plans = Map::new();
    for (key, item) in values {
        let inner = one(item)?;
        if !inner.is_null() {
            plans.insert(key.clone(), inner);
        }
    }
    Ok(if plans.is_empty() {
        Value::Null
    } else {
        json!({"t": "map", "m": plans})
    })
}

/// The plan of an untyped value: the kinds of its numbers, for a host that asks.
fn untyped(value: &mut Value, numbers: bool) -> Result<Value, Fault> {
    let one = |item: &mut Value| untyped(item, numbers);
    match value {
        _ if !numbers => Ok(Value::Null),
        Value::Array(held) => items(held.iter_mut(), one),
        Value::Object(held) => members(held.iter_mut(), one),
        Value::Number(_) => {
            let kind = match super::c_api::json_number_kind(value)? {
                "Float" => "float",
                "WideInteger" => "big",
                _ => "int",
            };
            Ok(json!({ "t": kind }))
        }
        _ => Ok(Value::Null),
    }
}

/// The plan of a value that already took its shape; a number member is rewritten as a float.
fn plan(reference: &Value, value: &mut Value, asked: Asked) -> Result<Value, Fault> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let of = |item: &mut Value| plan(&reference["of"], item, asked);
    match reference["k"].as_str() {
        Some("type") => named(
            reference["name"].as_str().ok_or("missing name")?,
            value,
            asked,
        ),
        Some("struct") => record(
            reference["fields"].as_object().ok_or("missing fields")?,
            value,
            asked,
            true,
            false,
        ),
        Some("list") => items(value.as_array_mut().into_iter().flatten(), of),
        Some("map") => members(value.as_object_mut().into_iter().flatten(), of),
        Some("json" | "json_object") => untyped(value, asked.numbers),
        Some("bytes") => {
            super::c_api::decode_base64(value.as_str().unwrap_or_default())
                .map_err(|_| "not base64")?;
            Ok(json!({"t": "bytes"}))
        }
        Some("number") => {
            if let Some(number) = value.as_f64().and_then(Number::from_f64) {
                *value = Value::Number(number);
            }
            Ok(Value::Null)
        }
        _ => Ok(Value::Null),
    }
}

/// The answer of `WireDecode`; a value that does not take its type is `decode_failed`.
pub(super) fn answer(raw: &str) -> Value {
    let mut input = match super::parse_wrapped_request(raw, super::WRAPPER_DEPTH) {
        Ok(input) => input,
        Err(error) => return super::error_envelope(error),
    };
    // A host that reads into an optional place says so: null is then no value of any type.
    if input["optional"] == true && input["value"].is_null() {
        return json!({"ok": true, "data": {"value": null, "plan": null}});
    }
    let value = input["value"].take();
    // a catalogue reference, or the `ref` of a host's own type table
    let reference = match input.get("ref") {
        Some(reference) => host_ref(reference),
        None => Ok(input["type"].take()),
    };
    let tag = match input["tag"].as_str() {
        Some("unions") => Tag::Unions,
        Some("records") => Tag::Records,
        _ => Tag::None,
    };
    let asked = Asked {
        tag,
        numbers: input["numbers"] == true,
    };
    let decoded = reference.and_then(|reference| {
        let mut value = walk_ref(&reference, value, Direction::Decode)?;
        let plan = plan(&reference, &mut value, asked)?;
        Ok(json!({"value": value, "plan": plan}))
    });
    match decoded {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(fault) => fault.envelope("decode_failed", "value"),
    }
}

#[cfg(test)]
mod tests {
    use super::answer;
    use serde_json::{json, Value};

    fn ask(reference: Value, value: Value) -> Value {
        answer(&json!({"type": reference, "value": value}).to_string())
    }

    #[test]
    fn a_name_an_open_request_type_lacks_is_not_its_extra() {
        let asked = |value: Value| {
            let input = json!({"type": {"k": "type", "name": "ModelConfig"}, "value": value});
            super::answer(&input.to_string())["data"]["plan"].clone()
        };
        let plan = asked(json!({"modle": 1, "extra": {"a": 1}, "temperature": 1}));
        assert_eq!(plan["k"], json!(["extra", "temperature"]), "{plan}");
        assert_eq!(plan["x"], json!(["modle"]), "{plan}");
        // what is no object is not the member, and is refused when it is sent back
        assert_eq!(asked(json!({"extra": 1}))["x"], json!(["extra"]));
    }

    #[test]
    fn a_host_without_a_plan_reads_it_in_the_value() {
        let asked = |tag: &str, value: Value| {
            let input =
                json!({"type": {"k": "type", "name": "ContentPart"}, "tag": tag, "value": value});
            answer(&input.to_string())["data"]["value"].to_string()
        };
        let part = json!({"type": "text", "text": "a"});
        for tag in ["unions", "records"] {
            assert!(
                asked(tag, part.clone()).contains(r#""\u0000ish":[1e+9990,"TextPart",[],[]]"#),
                "{}",
                asked(tag, part.clone())
            );
        }
        // a catalogue type that keeps unknown members, and one that already has the record's name
        let kept = |tag: &str| {
            let input = json!({"type": {"k": "type", "name": "ModelUsage"}, "tag": tag, "value":
                {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "\u{0}ish": "mine"}});
            answer(&input.to_string())["data"]["value"].to_string()
        };
        assert!(
            kept("records").contains(r#"["\u0000ish"],[],"mine"]"#),
            "{}",
            kept("records")
        );
        assert_eq!(asked("", part.clone()), part.to_string());
    }

    #[test]
    fn untyped_numbers_are_named_for_a_host_that_asks() {
        let input = json!({"type": {"k": "json"}, "numbers": true,
            "value": {"a": [1, 1.5, 18446744073709551616_u128.to_string()], "b": "x"}});
        let raw = input
            .to_string()
            .replace("\"18446744073709551616\"", "18446744073709551616");
        let plan = &answer(&raw)["data"]["plan"];
        assert_eq!(
            plan["m"]["a"]["i"],
            json!([{"t": "int"}, {"t": "float"}, {"t": "big"}])
        );
        assert!(ask(json!({"k": "json"}), json!([1]))["data"]["plan"].is_null());
    }

    #[test]
    fn one_answer_plans_a_record_and_everything_in_it() {
        let item = json!({"k": "struct", "fields": {
            "data": {"type": {"k": "bytes"}}, "score": {"type": {"k": "number"}},
            "secret": {"type": {"k": "json"}, "hidden": true}}});
        let list = json!({"k": "list", "of": item});
        let got = ask(
            list.clone(),
            json!([{"data": "YQ==", "score": 1, "secret": 2, "late": 3}, {"data": null}]),
        );
        let plan = &got["data"]["plan"];
        assert_eq!(plan["i"][0]["f"], json!({"data": {"t": "bytes"}}));
        assert_eq!(plan["i"][0]["h"], json!(["secret"]));
        assert_eq!(plan["i"][1]["n"], json!(["data"]));
        assert_eq!(got["data"]["value"][0]["score"].to_string(), "1.0");
        let by_ref = answer(&json!({"ref": ["l", "y"], "value": ["YQ=="]}).to_string());
        assert_eq!(
            by_ref["data"]["plan"],
            json!({"t": "list", "i": [{"t": "bytes"}]})
        );
        let refused = ask(list, json!([{"data": "not base64"}]));
        assert_eq!(refused["code"], "decode_failed");
    }
}

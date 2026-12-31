//! Wire transformations shared by the host bindings.

use serde_json::Value;

/// The known members of a value that were sent as an explicit `null`: a value decoded from Rust writes them back as
/// `null`, and a member that was absent stays absent. Two values that differ only in this are equal.
#[derive(Clone, Debug, Default)]
pub struct Nulls(Vec<&'static str>);

impl PartialEq for Nulls {
    fn eq(&self, _: &Nulls) -> bool {
        true
    }
}

impl Nulls {
    /// No member was sent as null.
    pub fn none() -> Nulls {
        Nulls(Vec::new())
    }

    /// The members of `known` that `raw` carries as null.
    pub fn of(raw: &Value, known: &[&'static str]) -> Nulls {
        Nulls(wire_nulls(raw, known))
    }

    /// Writes the recorded nulls into `value`.
    pub fn write(&self, value: &mut Value) {
        restore_nulls(value, &self.0);
    }
}

/// Names of known members explicitly sent as null.
pub fn wire_nulls<'a>(value: &Value, known: &[&'a str]) -> Vec<&'a str> {
    known
        .iter()
        .copied()
        .filter(|key| value.get(*key).is_some_and(Value::is_null))
        .collect()
}

/// Reads an explicit null of the members named as a member left out, for those whose host type has no null: bytes that
/// may be left out. `wire_nulls` still says they were sent, so they are written back.
pub fn unset_nulls(value: &mut Value, members: &[&str]) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, item| !(item.is_null() && members.contains(&key.as_str())));
    }
}

/// Restore explicit nulls without overwriting a value subsequently supplied by the host.
pub fn restore_nulls(value: &mut Value, nulls: &[&str]) {
    if let Some(members) = value.as_object_mut() {
        for key in nulls {
            members.entry(*key).or_insert(Value::Null);
        }
    }
}

/// Omit the empty extra member of a request that sends its extra members.
pub fn omit_empty_extra(value: &mut Value) {
    if let Some(members) = value.as_object_mut() {
        if members
            .get("extra")
            .and_then(Value::as_object)
            .is_some_and(|extra| extra.is_empty())
        {
            members.remove("extra");
        }
    }
}

/// Supply the empty extra map expected by a host record's decoder when it was absent or null.
pub fn prepare_extra(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(members) = value.as_object_mut() {
        let extra = members.entry("extra").or_insert(Value::Null);
        if extra.is_null() {
            *extra = Value::Object(Default::default());
        }
    }
    value
}

/// The JSON text carried by a quoted Go field, using its native float spelling when present.
pub(super) fn wire_quote(input: Value) -> Result<Value, String> {
    let text = input["float"]
        .as_str()
        .or_else(|| input["marked"].as_str())
        .ok_or("missing wire text")?;
    serde_json::from_str::<Value>(text).map_err(|error| error.to_string())?;
    Ok(Value::String(text.to_owned()))
}

/// Omit absent members of a request object, leaving nested values untouched.
pub fn wire_present(mut value: Value) -> Value {
    if let Some(members) = value.as_object_mut() {
        members.retain(|_, member| !member.is_null());
    }
    value
}

#[cfg(test)]
mod tests {
    use super::wire_present;
    use serde_json::json;

    #[test]
    fn quoted_fields_preserve_native_float_spelling() {
        assert_eq!(
            super::wire_quote(json!({"marked": "1.0", "float": "1"})).unwrap(),
            json!("1")
        );
        assert_eq!(
            super::wire_quote(json!({"marked": "\"text\"", "float": null})).unwrap(),
            json!("\"text\"")
        );
        assert!(super::wire_quote(json!({"marked": "invalid"})).is_err());
    }

    #[test]
    fn an_extra_left_out_or_null_is_the_empty_map() {
        for value in [json!({}), json!({"extra": null})] {
            assert_eq!(super::prepare_extra(&value), json!({"extra": {}}));
        }
        let held = json!({"extra": {"a": 1}});
        assert_eq!(super::prepare_extra(&held), held);
    }

    #[test]
    fn explicit_nulls_follow_the_schema() {
        let value = json!({"known": null, "other": null, "value": 1});
        let nulls = super::wire_nulls(&value, &["known", "missing", "value"]);
        assert_eq!(nulls, vec!["known"]);
        let mut written = json!({"known": 2});
        super::restore_nulls(&mut written, &["known", "missing"]);
        assert_eq!(written, json!({"known": 2, "missing": null}));
    }

    #[test]
    fn only_top_level_absent_members_are_omitted() {
        assert_eq!(
            wire_present(json!({"absent": null, "empty": "", "nested": {"data": null}})),
            json!({"empty": "", "nested": {"data": null}})
        );
        assert_eq!(wire_present(json!(null)), json!(null));
    }
}

/// Write the members an object keeps beside the ones its type declares.
pub(super) fn wire_beside(mut input: Value) -> Result<Value, String> {
    let object = input.as_object_mut().ok_or("expected an object")?;
    let base = object.remove("base").ok_or("missing base")?;
    let members = object.remove("members").ok_or("missing members")?;
    let mut base = base.as_object().cloned().ok_or("base must be an object")?;
    base.extend(
        members
            .as_object()
            .cloned()
            .ok_or("members must be an object")?,
    );
    Ok(Value::Object(base))
}

/// The member under which a host records what an object holds beside its visible members: a list of the mark
/// `1e+9990`, the unknown members, the ones the host fills and the names of the members that were read as null. The
/// mark is a number beyond every 64-bit float, which Rust refuses anywhere else and no host can read from a value, so
/// no text, key or number of a caller is taken for a record.
///
/// A host that does not leave members out itself writes two more lists after those: the members left out while they are
/// a null that was not read as one, and the ones left out while they are an empty text or object. A record with the mark alone
/// stands for no value: its member is left out, and in a list it is null.
pub(super) const HOST_RECORD: &str = "\u{0}ish";
pub(super) const HOST_RECORD_MARK: &str = "1e+9990";

fn marked(record: &Value) -> bool {
    record[0]
        .as_number()
        .is_some_and(|mark| mark.to_string() == HOST_RECORD_MARK)
}

/// Whether `value` is a record that stands for no value.
fn absent(value: &Value) -> bool {
    value.as_object().is_some_and(|members| members.len() == 1)
        && value[HOST_RECORD].as_array().map(Vec::len) == Some(1)
        && marked(&value[HOST_RECORD])
}

/// `value` with every host record folded into its object: the unknown members, over them the visible ones, over them
/// the filled ones, and a null for a recorded member none of them holds. `nulls` gets the path of each recorded member
/// that is null.
pub(super) fn host_records(
    value: Value,
    path: &mut Vec<String>,
    nulls: &mut Vec<Vec<String>>,
) -> Value {
    let inside =
        |path: &mut Vec<String>, nulls: &mut Vec<Vec<String>>, segment: String, item: Value| {
            path.push(segment);
            let item = host_records(item, path, nulls);
            path.pop();
            item
        };
    match value {
        Value::Array(items) => items
            .into_iter()
            .enumerate()
            .map(|(at, item)| match absent(&item) {
                true => Value::Null,
                false => inside(path, nulls, at.to_string(), item),
            })
            .collect(),
        Value::Object(mut members) => {
            if members.get(HOST_RECORD).is_some_and(marked) {
                let mut parts = match members.get_mut(HOST_RECORD).map(Value::take) {
                    Some(Value::Array(parts)) => parts,
                    _ => Vec::new(),
                }
                .into_iter()
                .skip(1);
                let mut object = || match parts.next() {
                    Some(Value::Object(object)) => object,
                    _ => Default::default(),
                };
                let (mut merged, filled) = (object(), object());
                members.shift_remove(HOST_RECORD);
                let names = parts.next();
                let lists: Vec<Value> = parts.collect();
                let listed = |at: usize, key: &str| {
                    lists
                        .get(at)
                        .and_then(Value::as_array)
                        .is_some_and(|list| list.iter().any(|name| name == key))
                };
                let read_as_null = |key: &str| {
                    names
                        .as_ref()
                        .and_then(Value::as_array)
                        .is_some_and(|list| list.iter().any(|name| name == key))
                };
                members.retain(|key, item| match item {
                    Value::Null => !listed(0, key) || read_as_null(key),
                    Value::String(text) => !text.is_empty() || !listed(1, key),
                    Value::Object(inner) => !inner.is_empty() || !listed(1, key),
                    _ => true,
                });
                merged.extend(members);
                merged.extend(filled);
                if let Some(Value::Array(names)) = names {
                    for name in names.iter().filter_map(Value::as_str) {
                        if merged.entry(name).or_insert(Value::Null).is_null() {
                            nulls.push([path.as_slice(), &[name.to_string()]].concat());
                        }
                    }
                }
                members = merged;
            }
            Value::Object(
                members
                    .into_iter()
                    .filter(|(_, item)| !absent(item))
                    .map(|(key, item)| {
                        let item = inside(path, nulls, key.clone(), item);
                        (key, item)
                    })
                    .collect(),
            )
        }
        other => other,
    }
}

/// The answer of `HostRecords`: the text a host wrote, with its records folded and its floats written. A text that
/// cannot be read is refused here: with its records still in it, an operation would refuse it for their marks.
pub(super) fn host_records_text(raw: &str) -> Result<String, String> {
    let marked = super::non_finite::token_marks(raw);
    let text = super::non_finite::floats(&marked);
    // the marks are numbers only this reader takes; the request's own reader names why a text is unreadable
    let value = match super::read_wrapped::<Value>(&text, super::WRAPPER_DEPTH) {
        Ok(value) => value,
        Err(_) => match super::parse_wrapped_request(&text, super::WRAPPER_DEPTH) {
            Ok(value) => value,
            // nesting past every depth Rust reads is for the operation to refuse, with its own code
            Err(error) if error.contains("recursion limit") => return Ok(text),
            Err(error) => return Err(error),
        },
    };
    let folded = host_records(value, &mut Vec::new(), &mut Vec::new()).to_string();
    // a host that wrote bare tokens gets them back
    Ok(if marked == raw {
        folded
    } else {
        super::non_finite::bare_tokens(&folded)
    })
}

#[cfg(test)]
mod record_tests {
    #[test]
    fn only_the_named_nulls_are_read_as_left_out() {
        let mut value = serde_json::json!({"data": null, "other": null, "text": "a"});
        super::unset_nulls(&mut value, &["data", "text"]);
        assert_eq!(value, serde_json::json!({"other": null, "text": "a"}));
    }

    use super::{host_records, host_records_text};

    #[test]
    fn a_record_is_folded_into_its_object() {
        let record = r#""\u0000ish":[1e+9990,{"u":1,"a":0},{"h":"x"},["n","a"]]"#;
        let text = format!(r#"{{"at":[{{"a":2,{record}}}]}}"#);
        assert_eq!(
            host_records_text(&text).unwrap(),
            r#"{"at":[{"u":1,"a":2,"h":"x","n":null}]}"#
        );
        let mut nulls = Vec::new();
        let value = serde_json::from_str(&text).unwrap();
        host_records(value, &mut Vec::new(), &mut nulls);
        assert_eq!(nulls, [["at", "0", "n"]]);
    }

    #[test]
    fn a_host_leaves_the_leaving_out_to_the_record() {
        let omitted = r#"{"\u0000ish":[1e+9990]}"#;
        let record =
            r#""\u0000ish":[1e+9990,{},{},["kept"],["gone","kept","held"],["plain","held"]]"#;
        let text = format!(
            r#"{{"m":{omitted},"l":[{omitted}],"o":{{"gone":null,"kept":null,"any":null,"plain":"","other":"","held":"x",{record}}}}}"#
        );
        assert_eq!(
            host_records_text(&text).unwrap(),
            r#"{"l":[null],"o":{"kept":null,"any":null,"other":"","held":"x"}}"#
        );
        // bare tokens stay bare, and an empty object listed with the plain texts is left out
        let text =
            r#"{"o":{"n":NaN,"s":"NaN","extra":{},"\u0000ish":[1e+9990,{},{},[],[],["extra"]]}}"#;
        assert_eq!(
            host_records_text(text).unwrap(),
            r#"{"o":{"n":NaN,"s":"NaN"}}"#
        );
        // the same shapes without the mark are a caller's own
        let text = r#"{"m":{"\u0000ish":["1e+9990"]},"n":{"\u0000ish":[1]}}"#;
        assert_eq!(host_records_text(text).unwrap(), text);
        // a lone surrogate is refused for what it is, not for the mark of the record beside it
        let refused = host_records_text(r#"{"n":"\ud800","\u0000ish":[1e+9990]}"#).unwrap_err();
        assert!(refused.contains("Invalid JSON payload"), "{refused}");
        let deep = format!(r#"{{"v":{}{}}}"#, "[".repeat(400), "]".repeat(400));
        assert_eq!(host_records_text(&deep).unwrap(), deep);
    }

    /// The record member and every mark as a caller's own text, key and value, in the places a request carries them.
    #[test]
    fn what_a_caller_writes_is_never_taken_for_a_record_or_a_mark() {
        let reserved = [
            "\u{0}ish",
            "1e+9990",
            "1e+9001",
            "1e+9002",
            "1e+9003",
            "4614253070214989087e+9998",
            "1078530011e+9994",
            "\"\u{0}ish\":[1e+9990,{},{},[]]",
        ];
        for text in reserved {
            let request = serde_json::json!({
                "prompt": text,
                "arguments": { text: text, "\u{0}ish": [text, {"u": 1}, {}, []] },
                "metadata": { "\u{0}ish": text, text: ["\u{0}ish"] },
                "numbers": { "\u{0}ish": [0, 1.5] },
            });
            let written = request.to_string();
            assert_eq!(host_records_text(&written).unwrap(), written, "{text:?}");
            let marked = super::super::non_finite::bare_tokens(&written);
            assert_eq!(marked, written, "{text:?}");
        }
    }
}

/// `value` as a JSON value, for a place that cannot answer an error: one that cannot be written stands as a value nested
/// past every depth Rust reads, so the call that sends it fails with `encode_failed` and nothing else is sent for it.
pub fn wire_value_or_refused<T: serde::Serialize + ?Sized>(value: &T) -> Value {
    super::c_api::wire_value(value).unwrap_or_else(|_| {
        let mut refused = Value::Null;
        while super::c_api::wire_value(&refused).is_ok() {
            refused = Value::Array(vec![refused]);
        }
        refused
    })
}

#[cfg(test)]
mod beside_tests {
    use super::wire_beside;
    use serde_json::json;

    #[test]
    fn kept_members_are_written_beside_the_declared_ones() {
        let input = json!({"base":{"a":1}, "members":{"b":null, "extra":{"c":2}}});
        assert_eq!(
            wire_beside(input).unwrap(),
            json!({"a":1,"b":null,"extra":{"c":2}})
        );
    }
}

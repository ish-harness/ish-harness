//! Wire transformations shared by the host bindings.

use serde_json::Value;

/// Names of known members explicitly sent as null.
pub fn wire_nulls<'a>(value: &Value, known: &[&'a str]) -> Vec<&'a str> {
    known
        .iter()
        .copied()
        .filter(|key| value.get(*key).is_some_and(Value::is_null))
        .collect()
}

/// Restore explicit nulls without overwriting a value subsequently supplied by the host.
pub fn restore_nulls(value: &mut Value, nulls: &[&str]) {
    if let Some(members) = value.as_object_mut() {
        for key in nulls {
            members.entry(*key).or_insert(Value::Null);
        }
    }
}

/// The members not named by a record's schema.
pub fn wire_extra(value: &Value, known: &[&str]) -> serde_json::Map<String, Value> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !known.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Add the members of `value` that are not `known` to a host's extra members.
pub fn wire_extra_into(extra: &mut impl Extend<(String, Value)>, value: &Value, known: &[&str]) {
    extra.extend(wire_extra(value, known));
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
    fn explicit_nulls_and_extra_members_follow_the_schema() {
        let value = json!({"known": null, "other": null, "value": 1});
        let nulls = super::wire_nulls(&value, &["known", "missing", "value"]);
        assert_eq!(nulls, vec!["known"]);
        assert_eq!(
            super::wire_extra(&value, &["known"]),
            json!({"other": null, "value": 1})
                .as_object()
                .unwrap()
                .clone()
        );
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

/// Write a host's extra members beside a decoded object, or under its `extra` member
/// when the caller is constructing an open request.
pub(super) fn wire_beside(mut input: Value) -> Result<Value, String> {
    let object = input.as_object_mut().ok_or("expected an object")?;
    let base = object.remove("base").ok_or("missing base")?;
    let extra = object.remove("members").ok_or("missing members")?;
    let open = object
        .get("open")
        .and_then(Value::as_bool)
        .ok_or("missing open")?;
    let mut base = base.as_object().cloned().ok_or("base must be an object")?;
    if open {
        base.insert("extra".to_string(), extra);
    } else {
        base.extend(
            extra
                .as_object()
                .cloned()
                .ok_or("members must be an object")?,
        );
    }
    Ok(Value::Object(base))
}

#[cfg(test)]
mod beside_tests {
    use super::wire_beside;
    use serde_json::json;

    #[test]
    fn open_and_kept_members_have_distinct_locations() {
        let input = json!({"base":{"a":1}, "members":{"a":2,"b":null}, "open":true});
        assert_eq!(
            wire_beside(input.clone()).unwrap(),
            json!({"a":1,"extra":{"a":2,"b":null}})
        );
        let mut kept = input;
        kept["open"] = json!(false);
        assert_eq!(wire_beside(kept).unwrap(), json!({"a":2,"b":null}));
    }
}

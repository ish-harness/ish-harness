//! Wire transformations shared by the host bindings.

use serde_json::Value;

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

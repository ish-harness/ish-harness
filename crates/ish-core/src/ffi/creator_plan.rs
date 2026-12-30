//! Selection of a creator from host-supplied presence facts.

use serde_json::{json, Value};

pub(super) fn choice(input: Value) -> Result<Value, String> {
    let candidates = input.as_array().ok_or("candidates must be an array")?;
    for candidate in candidates {
        let name = candidate["name"].as_str().ok_or("name must be text")?;
        let present = candidate["present"]
            .as_bool()
            .ok_or("present must be boolean")?;
        if present {
            return Ok(json!({"variant": name}));
        }
    }
    Ok(json!({"variant": ""}))
}

/// Project an already encoded request onto the members of the selected creator.
pub(super) fn project(input: Value) -> Result<Value, String> {
    let mut request = input["request"]
        .as_object()
        .cloned()
        .ok_or("request must be an object")?;
    let members = input["members"]
        .as_array()
        .ok_or("members must be an array")?;
    if members.iter().any(|member| !member.is_string()) {
        return Err("members must be strings".into());
    }
    request.retain(|key, _| members.iter().any(|member| member.as_str() == Some(key)));
    Ok(json!({"request": request}))
}

#[cfg(test)]
mod tests {
    use super::{choice, project};
    use serde_json::json;

    #[test]
    fn selects_the_first_present_creator_or_the_default() {
        assert_eq!(
            choice(json!([{"name":"storage","present":false},{"name":"other","present":true}]))
                .unwrap(),
            json!({"variant":"other"})
        );
        assert_eq!(
            choice(json!([{"name":"storage","present":false}])).unwrap(),
            json!({"variant":""})
        );
        assert!(choice(json!([{"name":"storage","present":null}])).is_err());
    }
    #[test]
    fn projects_only_the_creator_members() {
        assert_eq!(
            project(json!({"request":{"path":"db","other":null},"members":["path"]})).unwrap(),
            json!({"request":{"path":"db"}})
        );
    }
}

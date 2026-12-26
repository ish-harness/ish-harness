//! Select a named host callback, its fallback, or the unregistered-handler error.

use serde_json::{json, Value};

pub(super) fn select(input: Value) -> Result<Value, String> {
    let name = input["name"].as_str().ok_or("name must be text")?;
    let names = input["names"].as_array().ok_or("names must be an array")?;
    let (route, index) = match names.iter().position(|entry| entry.as_str() == Some(name)) {
        Some(index) => ("named", Some(index)),
        None if input["fallback"] == true => ("fallback", Some(names.len())),
        None => ("missing", None),
    };
    Ok(json!({"route": route, "index": index}))
}

#[cfg(test)]
mod tests {
    use super::select;
    use serde_json::json;

    #[test]
    fn named_handlers_precede_fallbacks() {
        let mut input = json!({"name": "step", "names": ["step"], "fallback": true});
        assert_eq!(select(input.clone()).unwrap()["route"], "named");
        input["name"] = json!("other");
        assert_eq!(select(input.clone()).unwrap()["route"], "fallback");
        input["fallback"] = json!(false);
        assert_eq!(select(input).unwrap()["route"], "missing");
    }
}

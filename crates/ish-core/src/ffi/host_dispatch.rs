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
    if index.is_none() {
        let mut answer = super::host_argument_checks::require_answer(&json!(
            {"subject": "handler", "state": "not_registered", "name": name}
        ))?;
        answer["route"] = route.into();
        answer["index"] = Value::Null;
        return Ok(answer);
    }
    Ok(json!({"route": route, "index": index}))
}

/// The function of the host's table that a reserved callback's request names (the member `field` of its `arguments`), or
/// the `not_registered` error of `subject`.
pub(super) fn selected(input: Value) -> Result<Value, String> {
    let field = input["field"].as_str().ok_or("field must be text")?;
    let names = input["names"].as_array().ok_or("names must be an array")?;
    let name = &input["arguments"][field];
    if let Some(index) = names
        .iter()
        .position(|entry| entry == name && name.is_string())
    {
        return Ok(json!({"name": name, "index": index}));
    }
    let name = name.as_str().map(Value::from);
    super::host_argument_checks::require_state(&json!(
        {"subject": input["subject"], "state": "not_registered", "name": name}
    ))
}

/// The `HostSelected` request of a callback's `arguments`: only the member that names the function is written for it,
/// whatever else the arguments hold.
pub fn selection_request<'a>(
    field: &str,
    subject: &str,
    names: impl Iterator<Item = &'a String>,
    arguments: &Value,
) -> Value {
    let named: serde_json::Map<_, _> = arguments
        .get(field)
        .map(|name| (field.to_string(), name.clone()))
        .into_iter()
        .collect();
    json!({"field": field, "subject": subject, "names": names.collect::<Vec<_>>(), "arguments": named})
}

/// Select the host handlers that have both a name and an implementation. `names` are those registered by name (an entry with
/// `listed: false` is served but not registered); `fallback` is the index of the last given entry that serves every other name.
pub(super) fn bindings(input: Value) -> Result<Value, String> {
    let entries = input.as_array().ok_or("bindings must be an array")?;
    let (mut selected, mut names, mut fallback) = (Vec::new(), Vec::new(), None);
    for (index, entry) in entries.iter().enumerate() {
        if entry["given"] != true {
            continue;
        }
        if entry["fallback"] == true {
            fallback = Some(index);
            continue;
        }
        let Some(name) = entry["name"].as_str() else {
            continue;
        };
        if entry["async_void"] == true {
            return Err(super::host_argument_checks::async_void(name));
        }
        selected.push(json!({"index": index, "name": name}));
        if entry["listed"] != false {
            names.push(name);
        }
    }
    Ok(json!({"bindings": selected, "names": names, "fallback": fallback}))
}

/// `HostRegistration`: [`bindings`] of `offered` for a request that registers `names` already: the answer's `names` is the whole
/// list to register, those first and in their order, then the ones bound here.
pub(super) fn registration(input: Value) -> Result<Value, String> {
    let mut plan = bindings(input["offered"].clone())?;
    let mut names = match &input["names"] {
        Value::Null => Vec::new(),
        names => names.as_array().ok_or("names must be an array")?.clone(),
    };
    names.extend(plan["names"].as_array().into_iter().flatten().cloned());
    plan["names"] = Value::Array(names);
    Ok(plan)
}

/// The refusal of two functions under one name, in the words `agent.request.compose` uses for two tools of one name.
pub(super) fn duplicate_name(name: &str) -> String {
    format!("Duplicate tool name: {name}")
}

/// Bind host-provided functions under their names. The entry that receives the names refuses one listed twice
/// ([`duplicate_name`]), so no function replaces another.
pub fn bind_routes<T>(
    items: Vec<(Option<String>, Option<T>)>,
) -> (Vec<String>, std::collections::HashMap<String, T>) {
    let mut names = Vec::new();
    let mut routes = std::collections::HashMap::new();
    for binding in items {
        if let (Some(name), Some(route)) = binding {
            names.push(name.clone());
            routes.insert(name, route);
        }
    }
    (names, routes)
}

#[cfg(test)]
mod tests {
    use super::{bindings, registration, select, selected};
    use serde_json::json;

    #[test]
    fn named_handlers_precede_fallbacks() {
        let mut input = json!({"name": "step", "names": ["step"], "fallback": true});
        assert_eq!(select(input.clone()).unwrap()["route"], "named");
        input["name"] = json!("other");
        assert_eq!(select(input.clone()).unwrap()["route"], "fallback");
        input["fallback"] = json!(false);
        let missing = select(input).unwrap();
        assert_eq!(missing["route"], "missing");
        assert_eq!(missing["failure"]["code"], "host_callback_not_registered");
    }

    #[test]
    fn a_selected_function_is_registered_or_refused() {
        let ask = |arguments| {
            selected(
                json!({"field": "hook", "subject": "host_persistence", "names": ["save"],
                "arguments": arguments}),
            )
        };
        assert_eq!(
            ask(json!({"hook": "save"})).unwrap(),
            json!({"name": "save", "index": 0})
        );
        for arguments in [
            json!({"hook": "load"}),
            json!({}),
            json!({"hook": 1}),
            json!(null),
        ] {
            assert!(ask(arguments).unwrap_err().contains("not"));
        }
    }

    #[test]
    fn a_registration_answers_the_whole_list_of_names() {
        let offered = json!([{"name": "b", "given": true}, {"name": "c", "given": false}]);
        let plan = registration(json!({"names": ["a"], "offered": offered})).unwrap();
        assert_eq!(plan["names"], json!(["a", "b"]));
        assert_eq!(plan["bindings"], json!([{"index": 0, "name": "b"}]));
        // A Go host with no name yet sends a nil list.
        let plan = registration(json!({"names": null, "offered": offered})).unwrap();
        assert_eq!(plan["names"], json!(["b"]));
        assert!(registration(json!({"names": "a", "offered": []})).is_err());
    }

    #[test]
    fn only_the_naming_member_is_asked_about() {
        let names = ["save".to_string()];
        let asked = super::selection_request(
            "hook",
            "host_persistence",
            names.iter(),
            &json!({"hook": "save", "value": "large"}),
        );
        assert_eq!(asked["arguments"], json!({"hook": "save"}));
        assert_eq!(
            selected(asked).unwrap(),
            json!({"name": "save", "index": 0})
        );
        let asked = super::selection_request("hook", "s", names.iter(), &json!(null));
        assert!(selected(asked).is_err());
    }

    #[test]
    fn bindings_keep_only_named_implementations() {
        let input = json!([
            {"name": "step", "given": true},
            {"name": "unused", "given": false},
            {"name": null, "given": true},
            {"name": 3, "given": true},
            {"name": "", "given": true},
            {"name": "step", "given": true}
        ]);
        assert_eq!(
            bindings(input).unwrap()["bindings"],
            json!([{"index": 0, "name": "step"}, {"index": 4, "name": ""}, {"index": 5, "name": "step"}])
        );
        let plan = bindings(json!([
            {"name": "shown", "given": true},
            {"name": "hidden", "given": true, "listed": false},
            {"given": true, "fallback": true},
            {"given": false, "fallback": true}
        ]))
        .unwrap();
        assert_eq!(plan["names"], json!(["shown"]));
        assert_eq!(plan["fallback"], 2);
        assert!(bindings(json!({})).is_err());
    }
}

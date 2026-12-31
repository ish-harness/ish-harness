//! Plan the host bindings of a batch of MCP registrations.

use super::UniversalHandleRegistry;
use serde_json::{json, Value};

/// Register descriptors in order and tell the host which offered functions to keep. Two entries of one name are
/// refused and nothing is registered. A missing installation index means the server already owns that binding (it was
/// registered by an earlier call).
pub(super) fn register(args: &Value, registry: &UniversalHandleRegistry) -> Result<Value, String> {
    let entries = args
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| super::invalid_argument("MCP bindings need an entries array"))?;
    let handle = super::mcp::server_handle("mcp.server.register", args)?;
    let mut catalog = registry
        .mcp_servers
        .get_mut(handle)
        .ok_or_else(|| super::invalid_argument("Invalid MCP server handle"))?;
    let mut updated = catalog.clone();
    let mut handlers = Vec::with_capacity(entries.len());
    let mut installations = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let registration = json!({
            "handle": args["handle"], "kind": args["kind"],
            "descriptor": entry["descriptor"], "has_handler": entry["has_handler"]
        });
        let answer = super::mcp::register_in_catalog(&registration, &mut updated)?;
        let handler = answer["handler"].clone();
        if handlers.contains(&handler) {
            let member = &entry["descriptor"]["name"];
            return Err(super::host_dispatch::duplicate_name(
                member.as_str().unwrap_or_default(),
            ));
        }
        if answer["added"].as_bool() == Some(true) {
            installations.push(json!({"handler": handler, "index": index}));
        }
        handlers.push(handler);
    }
    *catalog = updated;
    Ok(json!({"handlers": handlers, "installations": installations}))
}

#[cfg(test)]
mod tests {
    use super::register;
    use serde_json::json;

    #[test]
    fn two_functions_of_one_name_are_refused_and_nothing_is_registered() {
        let registry = super::super::global_registry();
        let created = super::super::mcp::dispatch("mcp.server.create", &json!({}), registry)
            .unwrap()
            .unwrap();
        let handle = created["handle"].as_str().unwrap();
        let entries = |names: &[&str]| {
            let entries: Vec<_> = names
                .iter()
                .map(|name| json!({"descriptor":{"name":name}, "has_handler":true}))
                .collect();
            json!({"handle":handle, "kind":"tool", "entries":entries})
        };
        let error = register(&entries(&["other", "echo", "echo"]), registry).unwrap_err();
        assert_eq!(error, "Duplicate tool name: echo");
        let first = register(&entries(&["echo", "other"]), registry).unwrap();
        assert_eq!(
            first["installations"],
            json!([{"handler":"tool:echo","index":0}, {"handler":"tool:other","index":1}])
        );
        // A later call keeps the function the server already owns.
        let again = register(&entries(&["echo"]), registry).unwrap();
        assert_eq!(again["handlers"], json!(["tool:echo"]));
        assert_eq!(again["installations"], json!([]));
        registry.mcp_servers.remove(handle);
    }
}

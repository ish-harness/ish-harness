//! Rules about the persistence and storage-connector arguments a host passes in.
//!
//! A host reports a fact about the value it was given (its kind, or which methods a connector
//! implements); Rust decides whether the combination is acceptable and words the error, so every
//! SDK raises the same typed error.

use serde_json::{json, Value};

/// What `persistence.resolve` accepts as its persistence argument.
pub(super) const RESOLVE_ARGUMENT: &str =
    "persistence must be null, a path string or a PersistenceStore";

const CONNECTOR_REQUIREMENT: &str = "StorageConnector must implement query(collection, filters, order_by, descending, limit) or scan(collection)";

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    match op {
        "persistence.argument.check" => Some(check_argument(op, args)),
        "storage.callback.plan" => Some(plan_callback(op, args)),
        _ => None,
    }
}

fn field<'a>(args: &'a Value, op: &str, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(super::invalid_argument(format!(
            "{op} needs a string {name}"
        ))),
    }
}

/// `persistence.argument.check`: the host reports the kind of a persistence argument; Rust refuses
/// a kind the argument does not accept.
fn check_argument(op: &str, args: &Value) -> Result<Value, String> {
    let argument = field(args, op, "argument")?;
    let kind = field(args, op, "kind")?;
    if !matches!(
        kind,
        "none" | "string" | "rust_store" | "host_object" | "other"
    ) {
        return Err(super::invalid_argument(format!(
            "{op} kind must be none, string, rust_store, host_object or other, not '{kind}'"
        )));
    }
    let refusal = match (argument, kind) {
        ("resolve", "none" | "string" | "rust_store") => None,
        ("resolve", _) => Some(RESOLVE_ARGUMENT),
        ("store", "none") => Some("persistence is required"),
        ("store", _) => None,
        ("persistence_handle", "none" | "string" | "rust_store") => None,
        ("persistence_handle", _) => Some(
            "persistence_handle accepts a Rust persistence handle; pass host persistence via host_persistence",
        ),
        ("host_persistence", "rust_store") => Some(
            "host_persistence accepts a host persistence object; pass Rust handles via persistence_handle",
        ),
        ("host_persistence", _) => None,
        _ => {
            return Err(super::invalid_argument(format!(
                "{op} argument must be resolve, store, persistence_handle or host_persistence, not '{argument}'"
            )))
        }
    };
    match refusal {
        Some(message) => Err(super::invalid_argument(message)),
        None => Ok(json!({"argument": argument})),
    }
}

/// Every method a host connector may implement: the six record operations and the three of a
/// workflow step store.
const CONNECTOR_METHODS: [&str; 9] = [
    "get",
    "put",
    "put_if",
    "query",
    "scan",
    "delete",
    "get_step_result",
    "claim_workflow_step",
    "save_step_result",
];
const RECORD_METHODS: [&str; 4] = ["get", "put", "put_if", "delete"];
const STEP_STORE_METHODS: [&str; 3] =
    ["get_step_result", "claim_workflow_step", "save_step_result"];

/// The methods the host declares its connector implements (`connector_methods`), or `None` when the
/// host declares none (Rust then trusts `scan_mode` alone).
fn declared_methods(options: &Value) -> Result<Option<Vec<&str>>, String> {
    let names = match options.get("connector_methods") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(names)) => names,
        Some(_) => {
            return Err(super::invalid_argument(
                "connector_methods must be an array of method names",
            ))
        }
    };
    names
        .iter()
        .map(|name| {
            name.as_str()
                .and_then(|name| {
                    CONNECTOR_METHODS
                        .iter()
                        .find(|known| **known == name)
                        .copied()
                })
                .ok_or_else(|| {
                    super::invalid_argument(format!(
                        "connector_methods names unknown method {name}; known: {}",
                        CONNECTOR_METHODS.join(", ")
                    ))
                })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Whether a host connector is opened in scan mode, from the options of
/// `ish_ffi_persistence_open_connector`.
///
/// A host that declares the methods its connector implements (`connector_methods`) has Rust decide:
/// the connector must implement `get`, `put`, `put_if` and `delete` and `query` or `scan`; it is
/// opened with pushdown when it implements `query` and in scan mode otherwise or when `scan_mode`
/// asks for it (which needs `scan`). Without a declaration `scan_mode` alone decides, default false.
pub(super) fn connector_scan_mode(options: &Value) -> Result<bool, String> {
    let requested = match options.get("scan_mode") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_bool().ok_or("scan_mode must be a boolean")?),
    };
    let Some(methods) = declared_methods(options)? else {
        return Ok(requested == Some(true));
    };
    let has = |name: &str| methods.contains(&name);
    let (has_query, has_scan) = (has("query"), has("scan"));
    if !has_query && !has_scan {
        return Err(super::invalid_argument(CONNECTOR_REQUIREMENT));
    }
    if let Some(missing) = RECORD_METHODS.iter().find(|name| !has(name)) {
        return Err(super::invalid_argument(format!(
            "StorageConnector must implement {missing}"
        )));
    }
    let scan_mode = requested == Some(true) || !has_query;
    if scan_mode && !has_scan {
        return Err(super::invalid_argument(
            "StorageConnector must implement scan(collection) to be opened in scan mode",
        ));
    }
    Ok(scan_mode)
}

/// A workflow step store (`workflow_adapter`) must implement its three methods, when the host
/// declares its connector's methods.
pub(super) fn check_step_store(options: &Value) -> Result<(), String> {
    let Some(methods) = declared_methods(options)? else {
        return Ok(());
    };
    match STEP_STORE_METHODS
        .iter()
        .find(|name| !methods.contains(name))
    {
        Some(missing) => Err(super::invalid_argument(format!(
            "WorkflowStepStore must implement {missing}"
        ))),
        None => Ok(()),
    }
}

/// `storage.callback.plan`: the host's storage callback receives Rust's request (`{"op": ...}`);
/// Rust says which connector method to call, with which positional arguments, and what the method
/// returns (`result`: `record_or_null`, `records`, `bool` or `ack`). The host calls that method of
/// its connector and answers the callback with the method's JSON result untouched; Rust accepts a
/// null `records` answer as an empty list. A request that names no known operation, or lacks an
/// argument, is refused here instead of being defaulted.
fn plan_callback(op: &str, args: &Value) -> Result<Value, String> {
    let parsed;
    let request = match args.get("request") {
        Some(Value::String(text)) => {
            parsed = serde_json::from_str::<Value>(text).map_err(|error| {
                super::invalid_argument(format!("{op} request is not JSON: {error}"))
            })?;
            &parsed
        }
        Some(value) => value,
        None => return Err(super::invalid_argument(format!("{op} needs a request"))),
    };
    let Some(object) = request.as_object() else {
        return Err(super::invalid_argument(format!(
            "{op} request must be a JSON object"
        )));
    };
    let name = object.get("op").and_then(Value::as_str).unwrap_or("");
    let member = |field: &str| -> Result<Value, String> {
        object.get(field).cloned().ok_or_else(|| {
            super::invalid_argument(format!(
                "storage connector operation '{name}' needs {field}"
            ))
        })
    };
    let text = |field: &str| -> Result<Value, String> {
        match member(field)? {
            value @ Value::String(_) => Ok(value),
            _ => Err(super::invalid_argument(format!(
                "storage connector operation '{name}' needs a string {field}"
            ))),
        }
    };
    let record = |field: &str| -> Result<Value, String> {
        match member(field)? {
            value @ Value::Object(_) => Ok(value),
            _ => Err(super::invalid_argument(format!(
                "storage connector operation '{name}' needs an object {field}"
            ))),
        }
    };
    let optional_count = |field: &str| -> Result<Value, String> {
        match member(field)? {
            Value::Null => Ok(Value::Null),
            value if value.as_u64().is_some() => Ok(value),
            _ => Err(super::invalid_argument(format!(
                "storage connector operation '{name}' needs {field} as a non-negative integer or null"
            ))),
        }
    };
    let (method, arguments, result) = match name {
        "get" => (
            "get",
            vec![text("collection")?, text("key")?],
            "record_or_null",
        ),
        "put" => (
            "put",
            vec![text("collection")?, text("key")?, record("record")?],
            "ack",
        ),
        "put_if" => (
            "put_if",
            vec![
                text("collection")?,
                text("key")?,
                record("record")?,
                optional_count("expected_revision")?,
            ],
            "bool",
        ),
        "scan" => ("scan", vec![text("collection")?], "records"),
        "delete" => ("delete", vec![text("collection")?, text("key")?], "bool"),
        "query" => {
            let order_by =
                match member("order_by")? {
                    value @ (Value::Null | Value::String(_)) => value,
                    _ => return Err(super::invalid_argument(
                        "storage connector operation 'query' needs order_by as a string or null",
                    )),
                };
            let descending = match member("descending")? {
                value @ Value::Bool(_) => value,
                _ => {
                    return Err(super::invalid_argument(
                        "storage connector operation 'query' needs a boolean descending",
                    ))
                }
            };
            (
                "query",
                vec![
                    text("collection")?,
                    record("filters")?,
                    order_by,
                    descending,
                    optional_count("limit")?,
                ],
                "records",
            )
        }
        "workflow_adapter" => {
            let method = object.get("method").and_then(Value::as_str).unwrap_or("");
            let Some((method, result)) = [
                ("get_step_result", "record_or_null"),
                ("claim_workflow_step", "bool"),
                ("save_step_result", "ack"),
            ]
            .into_iter()
            .find(|(known, _)| *known == method) else {
                return Err(super::invalid_argument(format!(
                    "unknown workflow step store method '{method}'"
                )));
            };
            (method, vec![record("arguments")?], result)
        }
        other => {
            return Err(super::invalid_argument(format!(
                "unknown storage connector operation '{other}'"
            )))
        }
    };
    Ok(json!({"op": name, "method": method, "args": arguments, "result": result}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(argument: &str, kind: &str) -> Result<Value, String> {
        check_argument(
            "persistence.argument.check",
            &json!({"argument": argument, "kind": kind}),
        )
    }

    #[test]
    fn argument_kinds_are_decided_by_rust() {
        for kind in ["none", "string", "rust_store"] {
            assert!(check("resolve", kind).is_ok());
            assert!(check("persistence_handle", kind).is_ok());
        }
        for kind in ["host_object", "other"] {
            let error = check("resolve", kind).unwrap_err();
            assert!(error.contains("persistence must be null, a path string or a PersistenceStore"));
            assert!(check("persistence_handle", kind)
                .unwrap_err()
                .contains("pass host persistence via host_persistence"));
        }
        assert!(check("store", "none")
            .unwrap_err()
            .contains("persistence is required"));
        assert!(check("store", "rust_store").is_ok());
        assert!(check("host_persistence", "rust_store")
            .unwrap_err()
            .contains("pass Rust handles via persistence_handle"));
        assert!(check("host_persistence", "host_object").is_ok());
        assert!(check("bogus", "none").is_err());
        assert!(check("resolve", "bogus").is_err());
    }

    fn methods(extra: &[&str]) -> Vec<Value> {
        ["get", "put", "put_if", "delete"]
            .iter()
            .chain(extra)
            .map(|name| json!(name))
            .collect()
    }

    #[test]
    fn connector_scan_mode_follows_the_declared_methods() {
        assert_eq!(connector_scan_mode(&json!({})), Ok(false));
        assert_eq!(connector_scan_mode(&json!({"scan_mode": true})), Ok(true));
        let declared = |extra: &[&str], mode: Value| {
            connector_scan_mode(&json!({"connector_methods": methods(extra), "scan_mode": mode}))
        };
        assert_eq!(declared(&["query", "scan"], Value::Null), Ok(false));
        assert_eq!(declared(&["query", "scan"], json!(true)), Ok(true));
        assert_eq!(declared(&["scan"], json!(false)), Ok(true));
        assert_eq!(declared(&["query"], Value::Null), Ok(false));
        assert!(declared(&["query"], json!(true))
            .unwrap_err()
            .contains("scan(collection)"));
        assert!(declared(&[], Value::Null)
            .unwrap_err()
            .contains("must implement query"));
    }

    #[test]
    fn a_connector_must_declare_every_record_method_and_only_known_ones() {
        for missing in ["get", "put", "put_if", "delete"] {
            let names: Vec<_> = methods(&["scan"])
                .into_iter()
                .filter(|n| n != missing)
                .collect();
            let error = connector_scan_mode(&json!({"connector_methods": names})).unwrap_err();
            assert!(
                error.contains(&format!("must implement {missing}")),
                "{error}"
            );
            assert!(error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX));
        }
        for bad in [json!("get"), json!([1]), json!(["get", "fetch"])] {
            let error = connector_scan_mode(&json!({"connector_methods": bad})).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{error}"
            );
        }
        assert!(
            connector_scan_mode(&json!({"connector_methods": ["get", "fetch"]}))
                .unwrap_err()
                .contains("unknown method")
        );
        // Null is no declaration.
        assert_eq!(
            connector_scan_mode(&json!({"connector_methods": null})),
            Ok(false)
        );
    }

    #[test]
    fn a_step_store_must_declare_its_three_methods() {
        assert!(check_step_store(&json!({})).is_ok());
        assert!(check_step_store(&json!({
            "connector_methods": ["get_step_result", "claim_workflow_step", "save_step_result"]
        }))
        .is_ok());
        for missing in ["get_step_result", "claim_workflow_step", "save_step_result"] {
            let names: Vec<_> = ["get_step_result", "claim_workflow_step", "save_step_result"]
                .into_iter()
                .filter(|n| *n != missing)
                .collect();
            let error = check_step_store(&json!({"connector_methods": names})).unwrap_err();
            assert!(
                error.contains(&format!("WorkflowStepStore must implement {missing}")),
                "{error}"
            );
        }
        assert!(check_step_store(&json!({"connector_methods": ["get"]})).is_err());
    }

    fn plan(request: Value) -> Result<Value, String> {
        plan_callback("storage.callback.plan", &json!({"request": request}))
    }

    #[test]
    fn the_plan_names_the_method_arguments_and_result_of_every_operation() {
        let cases = [
            (
                json!({"op": "get", "collection": "c", "key": "k"}),
                "get",
                json!(["c", "k"]),
                "record_or_null",
            ),
            (
                json!({"op": "put", "collection": "c", "key": "k", "record": {"a": 1}}),
                "put",
                json!(["c", "k", {"a": 1}]),
                "ack",
            ),
            (
                json!({"op": "put_if", "collection": "c", "key": "k", "record": {}, "expected_revision": null}),
                "put_if",
                json!(["c", "k", {}, null]),
                "bool",
            ),
            (
                json!({"op": "put_if", "collection": "c", "key": "k", "record": {}, "expected_revision": 18446744073709551615u64}),
                "put_if",
                json!(["c", "k", {}, 18446744073709551615u64]),
                "bool",
            ),
            (
                json!({"op": "scan", "collection": "c"}),
                "scan",
                json!(["c"]),
                "records",
            ),
            (
                json!({"op": "delete", "collection": "c", "key": "k"}),
                "delete",
                json!(["c", "k"]),
                "bool",
            ),
            (
                json!({"op": "query", "collection": "c", "filters": {"x": 1}, "order_by": null, "descending": true, "limit": 3}),
                "query",
                json!(["c", {"x": 1}, null, true, 3]),
                "records",
            ),
            (
                json!({"op": "workflow_adapter", "method": "get_step_result", "arguments": {"s": 1}}),
                "get_step_result",
                json!([{"s": 1}]),
                "record_or_null",
            ),
            (
                json!({"op": "workflow_adapter", "method": "claim_workflow_step", "arguments": {}}),
                "claim_workflow_step",
                json!([{}]),
                "bool",
            ),
            (
                json!({"op": "workflow_adapter", "method": "save_step_result", "arguments": {}}),
                "save_step_result",
                json!([{}]),
                "ack",
            ),
        ];
        for (request, method, arguments, result) in cases {
            let name = request["op"].clone();
            let planned = plan(request.clone()).unwrap();
            assert_eq!(
                planned,
                json!({"op": name, "method": method, "args": arguments, "result": result})
            );
            // The raw callback text plans the same.
            assert_eq!(plan(json!(request.to_string())).unwrap(), planned);
        }
    }

    #[test]
    fn the_plan_refuses_every_malformed_request_instead_of_defaulting() {
        for (request, needle) in [
            (json!("{not json"), "request is not JSON"),
            (json!([]), "request must be a JSON object"),
            (json!(3), "request must be a JSON object"),
            (json!({}), "unknown storage connector operation ''"),
            (
                json!({"op": "truncate"}),
                "unknown storage connector operation 'truncate'",
            ),
            (json!({"op": "get", "key": "k"}), "'get' needs collection"),
            (
                json!({"op": "get", "collection": 1, "key": "k"}),
                "needs a string collection",
            ),
            (json!({"op": "get", "collection": "c"}), "needs key"),
            (
                json!({"op": "put", "collection": "c", "key": "k", "record": []}),
                "needs an object record",
            ),
            (
                json!({"op": "put_if", "collection": "c", "key": "k", "record": {}}),
                "needs expected_revision",
            ),
            (
                json!({"op": "put_if", "collection": "c", "key": "k", "record": {}, "expected_revision": -1}),
                "non-negative integer or null",
            ),
            (
                json!({"op": "put_if", "collection": "c", "key": "k", "record": {}, "expected_revision": "1"}),
                "non-negative integer or null",
            ),
            (
                json!({"op": "query", "collection": "c", "filters": {}, "order_by": 1, "descending": false, "limit": null}),
                "order_by as a string or null",
            ),
            (
                json!({"op": "query", "collection": "c", "filters": {}, "order_by": null, "descending": "no", "limit": null}),
                "boolean descending",
            ),
            (
                json!({"op": "query", "collection": "c", "filters": [], "order_by": null, "descending": false, "limit": null}),
                "needs an object filters",
            ),
            (
                json!({"op": "query", "collection": "c", "filters": {}, "order_by": null, "descending": false, "limit": 1.5}),
                "needs limit as a non-negative",
            ),
            (
                json!({"op": "workflow_adapter", "method": "drop", "arguments": {}}),
                "unknown workflow step store method 'drop'",
            ),
            (
                json!({"op": "workflow_adapter", "arguments": {}}),
                "unknown workflow step store method ''",
            ),
            (
                json!({"op": "workflow_adapter", "method": "get_step_result"}),
                "needs arguments",
            ),
        ] {
            let error = plan(request.clone()).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{request}: {error}"
            );
            assert!(error.contains(needle), "{request}: {error}");
        }
        let missing = plan_callback("storage.callback.plan", &json!({})).unwrap_err();
        assert!(missing.contains("needs a request"), "{missing}");
        let via_dispatch = dispatch(
            "storage.callback.plan",
            &json!({"request": {"op": "scan", "collection": "c"}}),
        );
        assert_eq!(via_dispatch.unwrap().unwrap()["method"], "scan");
    }
}

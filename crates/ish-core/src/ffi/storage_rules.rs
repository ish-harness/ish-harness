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

/// Whether a host connector is opened in scan mode, from the options of
/// `ish_ffi_persistence_open_connector`.
///
/// A host that reports which methods its connector implements (`connector_query`,
/// `connector_scan`) has Rust decide: the connector must implement `query` or `scan`; it is opened
/// with pushdown when it implements `query` and in scan mode otherwise or when `scan_mode` asks
/// for it (which needs `scan`). Without those facts `scan_mode` alone decides, default false.
pub(super) fn connector_scan_mode(options: &Value) -> Result<bool, String> {
    let requested = match options.get("scan_mode") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_bool().ok_or("scan_mode must be a boolean")?),
    };
    let fact = |name: &str| match options.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| super::invalid_argument(format!("{name} must be a boolean"))),
    };
    let (query, scan) = (fact("connector_query")?, fact("connector_scan")?);
    if query.is_none() && scan.is_none() {
        return Ok(requested == Some(true));
    }
    let (has_query, has_scan) = (query == Some(true), scan == Some(true));
    if !has_query && !has_scan {
        return Err(super::invalid_argument(CONNECTOR_REQUIREMENT));
    }
    let scan_mode = requested == Some(true) || !has_query;
    if scan_mode && !has_scan {
        return Err(super::invalid_argument(
            "StorageConnector must implement scan(collection) to be opened in scan mode",
        ));
    }
    Ok(scan_mode)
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

    #[test]
    fn connector_scan_mode_follows_the_reported_methods() {
        assert_eq!(connector_scan_mode(&json!({})), Ok(false));
        assert_eq!(connector_scan_mode(&json!({"scan_mode": true})), Ok(true));
        let facts = |query, scan, mode: Value| {
            connector_scan_mode(
                &json!({"connector_query": query, "connector_scan": scan, "scan_mode": mode}),
            )
        };
        assert_eq!(facts(true, true, Value::Null), Ok(false));
        assert_eq!(facts(true, true, json!(true)), Ok(true));
        assert_eq!(facts(false, true, json!(false)), Ok(true));
        assert!(facts(true, false, Value::Null).is_ok_and(|scan| !scan));
        assert!(facts(true, false, json!(true))
            .unwrap_err()
            .contains("scan(collection)"));
        assert!(facts(false, false, Value::Null)
            .unwrap_err()
            .contains("must implement query"));
    }
}

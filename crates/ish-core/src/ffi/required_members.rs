//! The required members of every operation, enforced in Rust (rule 20).
//!
//! `schemas/operation-schemas.json` lists, per operation, the request members the call cannot do without
//! (`required`, and `anyOf` groups of `required` for an either-or form) and `required_order`, the order in which
//! the SDKs make them positional parameters. This module answers a call that lacks one with `invalid_argument`
//! before the operation runs, so no handler needs a placeholder default for them and no SDK checks for itself.
//!
//! A member is missing when it is absent, or null where its schema does not allow null. `handle` is not checked
//! here: each handler words its own "Invalid ... handle" error.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

/// What one operation's request must carry.
#[derive(Debug, Default)]
struct Requirements {
    /// Members that must all be present.
    all: Vec<Member>,
    /// Alternative groups: at least one group must be wholly present.
    any_of: Vec<Vec<Member>>,
}

/// One required member: its name, whether null is a value, and the shortest string it accepts (an empty string
/// is absent for a member whose schema says `minLength: 1`, so Rust and every SDK refuse it the same way).
#[derive(Debug)]
struct Member {
    name: String,
    null_is_value: bool,
    min_length: u64,
}

fn nullable(property: Option<&Value>) -> bool {
    match property {
        // No schema type (any JSON value) or an empty schema: null is a value.
        None => true,
        Some(schema) => match schema.get("type") {
            None => true,
            Some(Value::String(kind)) => kind == "null",
            Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "null"),
            Some(_) => true,
        },
    }
}

fn members(schema: &Value, required: &Value) -> Vec<Member> {
    required
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| *name != "handle")
        .map(|name| {
            let property = schema.get("properties").and_then(|p| p.get(name));
            Member {
                name: name.to_string(),
                null_is_value: nullable(property),
                min_length: property
                    .and_then(|p| p.get("minLength"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            }
        })
        .collect()
}

fn catalog() -> &'static HashMap<String, Requirements> {
    static CATALOG: OnceLock<HashMap<String, Requirements>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut table = HashMap::new();
        let operations = super::abi_operation_schemas()
            .get("operations")
            .and_then(Value::as_object);
        for (name, entry) in operations.into_iter().flatten() {
            let Some(schema) = entry.get("request_schema") else {
                continue;
            };
            let all = schema
                .get("required")
                .map(|required| members(schema, required))
                .unwrap_or_default();
            let any_of = schema
                .get("anyOf")
                .and_then(Value::as_array)
                .map(|groups| {
                    groups
                        .iter()
                        .filter_map(|group| group.get("required"))
                        .map(|required| members(schema, required))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !all.is_empty() || !any_of.is_empty() {
                table.insert(name.clone(), Requirements { all, any_of });
            }
        }
        table
    })
}

fn present(args: &Value, member: &Member) -> bool {
    match args.get(&member.name) {
        None => false,
        Some(Value::Null) => member.null_is_value,
        Some(Value::String(text)) => text.chars().count() as u64 >= member.min_length,
        Some(_) => true,
    }
}

/// Operations whose handler checks the either-or rule itself and words it for each bad payload (which transport,
/// which field does not apply), so the generic "requires a or b" message must not answer first: one error, the
/// most specific one, from Rust.
const OWN_EITHER_OR_CHECK: &[&str] = &["mcp.transport.start"];

/// `invalid_argument` naming the first required member of `op` that `args` lacks; `Ok` when every one is present
/// (or the operation has none). A payload that is not an object is left to the operation.
pub(super) fn require(op: &str, args: &Value) -> Result<(), String> {
    let Some(requirements) = catalog().get(op) else {
        return Ok(());
    };
    if !args.is_object() {
        return Ok(());
    }
    if let Some(missing) = requirements
        .all
        .iter()
        .find(|member| !present(args, member))
    {
        return Err(super::invalid_argument(format!(
            "{op} requires {}",
            missing.name
        )));
    }
    if !requirements.any_of.is_empty()
        && !OWN_EITHER_OR_CHECK.contains(&op)
        && !requirements
            .any_of
            .iter()
            .any(|group| group.iter().all(|member| present(args, member)))
    {
        let alternatives = requirements
            .any_of
            .iter()
            .map(|group| {
                group
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" and ")
            })
            .collect::<Vec<_>>()
            .join(" or ");
        return Err(super::invalid_argument(format!(
            "{op} requires {alternatives}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code(error: &str) -> String {
        let envelope = super::super::error_envelope(error.to_string());
        envelope["code"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn a_missing_required_member_is_invalid_argument() {
        let error = require("security.sanitize", &json!({})).unwrap_err();
        assert!(
            error.contains("security.sanitize requires payload"),
            "{error}"
        );
        assert_eq!(code(&error), "invalid_argument");
        assert!(require("security.sanitize", &json!({"payload": "x"})).is_ok());
    }

    #[test]
    fn null_is_missing_unless_the_member_may_be_null() {
        // `text` is a string: null does not count.
        assert!(require("security.masker.mask", &json!({"text": null})).is_err());
        // `payload` of events.publish is any JSON value: null is a payload.
        assert!(require("events.publish", &json!({"topic": "t", "payload": null})).is_ok());
        assert!(require("events.publish", &json!({"topic": "t"})).is_err());
    }

    #[test]
    fn handle_is_left_to_the_handler() {
        assert!(require("security.masker.mask", &json!({"text": "x"})).is_ok());
    }

    #[test]
    fn an_either_or_form_needs_one_group() {
        let error = require("data.blob.store", &json!({})).unwrap_err();
        assert!(error.contains("text or data"), "{error}");
        assert!(require("data.blob.store", &json!({"text": "a"})).is_ok());
        assert!(require("data.blob.store", &json!({"data": "AAE="})).is_ok());
        let error = require("eval.diff", &json!({"before_cases": []})).unwrap_err();
        assert!(error.contains("before_cases and after_cases"), "{error}");
        assert!(require("eval.diff", &json!({"before_cases": [], "after_cases": []})).is_ok());
    }

    #[test]
    fn an_empty_string_is_absent_where_the_schema_wants_at_least_one_character() {
        for args in [json!({}), json!({"source": ""})] {
            let error = require("document_index.create", &args).unwrap_err();
            assert!(
                error.contains("document_index.create requires source"),
                "{error}"
            );
            assert_eq!(code(&error), "invalid_argument");
        }
        assert!(require("document_index.create", &json!({"source": "a"})).is_ok());
        // An empty string that means something is not refused: "" is the in-memory database, "" is a source
        // tool no rule names.
        assert!(require("sqlite.dsn.parse", &json!({"dsn": ""})).is_ok());
        assert!(require(
            "data_policy.check",
            &json!({"handle": "h", "source_tool": "", "target_tool": "t"})
        )
        .is_ok());
        assert!(require(
            "data_policy.check",
            &json!({"handle": "h", "source_tool": "s", "target_tool": ""})
        )
        .is_err());
        // A string that may be empty stays valid.
        assert!(require("context.append", &json!({"key": "k", "content": ""})).is_ok());
    }

    #[test]
    fn the_three_silent_denials_are_refused() {
        for (op, args) in [
            ("data_policy.check", json!({"source_tool": "a"})),
            ("data_policy.engine.check", json!({"source_tool": "a"})),
            ("security.check_domain", json!({"url": "https://a.test"})),
        ] {
            let error = require(op, &args).unwrap_err();
            assert_eq!(code(&error), "invalid_argument", "{op}");
        }
    }
}

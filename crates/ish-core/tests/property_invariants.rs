//! Property checks for parsers and data contracts exposed by the Rust core.
//!
//! The audit mentioned a JSONPath selector parser, but there is no JSONPath
//! implementation in the current `ish-core` source tree. The data-plane
//! handle invariant below covers the actual reference format present today.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_core::abi::{validate_json, validate_schema};
use ish_core::interceptors::{TraceContext, TraceParent};
use ish_core::mcp::server_dispatch_json;
use ish_data_plane::ObjectTable;
use proptest::prelude::*;
use serde_json::Value;

fn arbitrary_json(depth: u32) -> BoxedStrategy<Value> {
    let scalar = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<String>().prop_map(Value::String),
    ];

    if depth == 0 {
        return scalar.boxed();
    }

    let array = prop::collection::vec(arbitrary_json(depth - 1), 0..4).prop_map(Value::Array);
    let object = prop::collection::btree_map(any::<String>(), arbitrary_json(depth - 1), 0..4)
        .prop_map(|entries| Value::Object(entries.into_iter().collect::<serde_json::Map<_, _>>()));
    prop_oneof![scalar, array, object].boxed()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn arbitrary_traceparent_text_never_panics_and_success_is_canonical(input in any::<String>()) {
        if let Ok(parsed) = TraceParent::parse(&input) {
            let formatted = TraceParent::format(
                &parsed.trace_id,
                &parsed.parent_id,
                &parsed.trace_flags,
            ).expect("a parsed traceparent formats successfully");
            prop_assert_eq!(TraceParent::parse(&formatted), Ok(parsed));
            prop_assert_eq!(&formatted, &formatted.to_ascii_lowercase());
        }
    }

    #[test]
    fn nonzero_trace_ids_round_trip(
        trace_id in any::<u128>(),
        parent_id in any::<u64>(),
        flags in any::<u8>(),
    ) {
        prop_assume!(trace_id != 0 && parent_id != 0);
        let trace_id = format!("{trace_id:032x}");
        let parent_id = format!("{parent_id:016x}");
        let flags = format!("{flags:02x}");
        let formatted = TraceParent::format(&trace_id, &parent_id, &flags).unwrap();
        let parsed = TraceParent::parse(&formatted).unwrap();
        prop_assert_eq!(parsed.trace_id, trace_id);
        prop_assert_eq!(parsed.parent_id, parent_id);
        prop_assert_eq!(parsed.trace_flags, flags);
    }

    #[test]
    fn arbitrary_trace_state_is_bounded_when_accepted(state in any::<String>()) {
        let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        if let Ok(context) = TraceContext::parse(parent, Some(&state)) {
            match context.tracestate {
                Some(state) => {
                    prop_assert!(state.is_ascii());
                    prop_assert!(state.len() <= 512);
                    let members = state.split(',').collect::<Vec<_>>();
                    prop_assert!((1..=32).contains(&members.len()));
                    prop_assert!(members.iter().all(|member| member.contains('=')));
                }
                None => prop_assert!(state.trim().is_empty()),
            }
        }
    }

    #[test]
    fn arbitrary_json_schema_and_instance_validation_is_total(
        schema in arbitrary_json(3),
        instance in arbitrary_json(3),
    ) {
        let _schema_errors = validate_schema(&schema);
        let _instance_errors = validate_json(&instance, &schema);
    }

    #[test]
    fn arbitrary_utf8_mcp_transport_input_returns_a_json_action(input in any::<String>()) {
        let response = server_dispatch_json(&input, "ish-test", "1", &[], &[], &[], None);
        prop_assert!(response.is_object());
        prop_assert!(response.get("action").and_then(Value::as_str).is_some());
        if response.get("action").and_then(Value::as_str) == Some("respond") {
            prop_assert!(response.get("response").is_some_and(Value::is_object));
        }
    }

    #[test]
    fn arbitrary_data_plane_payloads_round_trip_through_opaque_handles(payload in prop::collection::vec(any::<u8>(), 0..4096)) {
        let table = ObjectTable::new();
        let handle = table.store(&payload).unwrap();
        let full_handle = format!("$DATA:{}", ish_core::crypto::hash_sha256(&payload));
        prop_assert!(handle.starts_with("$DATA:"));
        prop_assert_eq!(table.get(&handle), Some(payload.clone()));
        prop_assert_eq!(table.get(&full_handle), Some(payload));
    }

    #[test]
    fn malformed_or_unknown_data_handles_fail_closed(
        payload in prop::collection::vec(any::<u8>(), 0..4096),
        suffix in any::<String>(),
    ) {
        let table = ObjectTable::new();
        let short_handle = table.store(&payload).unwrap();
        let full_handle = format!("$DATA:{}", ish_core::crypto::hash_sha256(&payload));
        let short_id = short_handle.strip_prefix("$DATA:").unwrap();
        let full_id = full_handle.strip_prefix("$DATA:").unwrap();

        // Ensure the generated candidate is not one of this table's live
        // capabilities, even in the (vanishingly unlikely) hash-prefix case.
        let candidate = if suffix == short_id || suffix == full_id {
            format!("{suffix}x")
        } else {
            suffix
        };
        let unknown_handle = format!("$DATA:{candidate}");
        prop_assert!(!table.contains(&unknown_handle));
        prop_assert_eq!(table.get(&unknown_handle), None);
    }
}

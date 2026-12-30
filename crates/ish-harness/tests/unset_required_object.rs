//! An unset required object member is absent on the wire (Rust answers invalid_argument): no default object is made for it.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::types::EvalRunGetRequest;
use serde_json::json;

#[test]
fn an_unset_required_object_member_is_omitted_on_the_wire() {
    let value = serde_json::to_value(EvalRunGetRequest::default().run_id("run")).unwrap();
    assert_eq!(value, json!({"run_id": "run"}));
    assert!(value.get("handle").is_none());
}

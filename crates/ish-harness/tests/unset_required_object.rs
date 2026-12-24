//! An unset required object member is absent on the wire (Rust answers invalid_argument): no default object is made for it.

use ish_harness::types::ApprovalResumeSessionBeginRequest;
use serde_json::json;

#[test]
fn an_unset_required_object_member_is_omitted_on_the_wire() {
    let value = serde_json::to_value(ApprovalResumeSessionBeginRequest::new("snap", true)).unwrap();
    assert_eq!(value, json!({"snapshot_id": "snap", "approved": true}));
    assert!(value.get("persistence_handle").is_none());
}

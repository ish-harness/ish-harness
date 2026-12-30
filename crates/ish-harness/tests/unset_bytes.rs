//! A binary member that may be left out reads an explicit null as unset, and writes it back.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::types::CryptoSha256Request;

#[test]
fn an_explicit_null_for_a_bytes_member_is_read_and_written_back() {
    let sent = serde_json::json!({"data": null});
    let request: CryptoSha256Request = serde_json::from_value(sent.clone()).expect("null is unset");
    assert_eq!(serde_json::to_value(&request).expect("written"), sent);
}

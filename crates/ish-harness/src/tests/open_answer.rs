//! The answer of an open call stays raw in the handle cell: each member is decoded when it is read.

use crate::runtime::Held;
use crate::types::Warning;
use serde_json::json;

#[test]
fn a_bad_member_is_decode_failed_when_it_is_read_and_the_others_still_read() {
    let held = Held::open(
        "cycle_detector_unknown".to_string(),
        json!({"warnings": 5, "max_concurrency": 3}),
        "Fleet",
    );
    let error = held.member::<Vec<Warning>>("warnings").unwrap_err();
    assert_eq!(error.code(), Some("decode_failed"));
    assert_eq!(
        held.member::<Option<i64>>("max_concurrency").unwrap(),
        Some(3)
    );
    held.close().unwrap();
}

//! A rejected retained request must release the SDK's session share.

use crate::runtime::{open_retained, Session};
use std::sync::Arc;

#[test]
fn an_invalid_retained_request_does_not_keep_the_session() {
    let session = Session::new(Default::default(), None, vec![]);
    assert!(open_retained(
        ish_core::ffi::ish_ffi_agent_host_open_completion,
        r#"{"handlers":[]}"#,
        Arc::clone(&session),
        0,
    )
    .is_err());
    assert_eq!(Arc::strong_count(&session), 1);
}

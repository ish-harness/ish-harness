//! An error built with a code of its own keeps it, as in every SDK.

use crate::errors::Error;

#[test]
fn a_constructed_error_keeps_the_code_it_was_given() {
    let error = Error::new("boom", Some("custom_code"), serde_json::Map::new(), None);
    assert_eq!(error.code(), Some("custom_code"));
    assert_eq!(error.message(), "boom");
}

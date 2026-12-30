//! The cause a failure envelope of Rust names is the source of the SDK's error.

#[test]
fn the_cause_of_a_failure_envelope_is_the_errors_source() {
    let text =
        r#"{"ok":false,"error":"no","code":"decode_failed","details":{},"cause":"why it failed"}"#;
    let error = crate::runtime::decode_envelope(Some(text.to_owned())).unwrap_err();
    let cause = std::error::Error::source(&error).map(ToString::to_string);
    assert_eq!(cause.as_deref(), Some("why it failed"));
}

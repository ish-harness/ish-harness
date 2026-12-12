//! The identity of a failed host callback, carried with the failure through Rust's `String` errors.
//!
//! Rust's runtime crates pass most errors as `String`. When a host callback fails and Rust lets that
//! failure end the native call, the error carries the callback's process-unique id as an in-band
//! marker ([`tag`]): `⟦ish-callback-failure:<id>⟧` appended to the message. The marker travels with
//! the text through every layer that propagates or wraps the error (`Step 'a' failed: <text>`,
//! `<error>; compensation failures: ...`, a typed run error's JSON) and the native call's error
//! envelope decodes it ([`split`]): the first marker names the failed callback (`details.callback_id`)
//! and every marker is removed from the text the host sees.
//!
//! A failure Rust recovers from must not keep its marker: a tool failure shown to the model
//! ([`crate::tool_backend::ToolCallError::from_legacy`] strips it from a recoverable failure), a
//! lifecycle context's error ([`crate::interceptors::LifecycleContext::complete`]), a recorded job
//! result, or a persisted workflow step. Those places [`strip`] the text, so data Rust keeps or shows
//! never carries a marker; an error that wraps a recovered failure's text names no callback.
//!
//! The marker holds no quote, backslash or control character, so it survives JSON encoding verbatim
//! and is removed from an encoded payload without breaking it.

use std::borrow::Cow;

const OPEN: &str = "\u{27E6}ish-callback-failure:";
const CLOSE: char = '\u{27E7}';

/// The marker of callback failure `id`.
pub fn marker(id: u64) -> String {
    format!("{OPEN}{id}{CLOSE}")
}

/// `message` as the error of failed host callback `id` (see the module docs).
pub fn tag(id: u64, message: impl Into<String>) -> String {
    let mut message = message.into();
    message.push_str(&marker(id));
    message
}

/// `message` tagged with `id` when there is one.
pub fn tag_optional(id: Option<u64>, message: impl Into<String>) -> String {
    match id {
        Some(id) => tag(id, message),
        None => message.into(),
    }
}

/// The well-formed markers in `text`: (start, end, id) byte ranges, in order.
fn markers(text: &str) -> Vec<(usize, usize, u64)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(OPEN) {
        let start = from + offset;
        let digits_start = start + OPEN.len();
        let digits = text[digits_start..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let digits_end = digits_start + digits;
        match (
            text[digits_start..digits_end].parse::<u64>(),
            text[digits_end..].starts_with(CLOSE),
        ) {
            (Ok(id), true) => {
                let end = digits_end + CLOSE.len_utf8();
                found.push((start, end, id));
                from = end;
            }
            _ => from = digits_start,
        }
    }
    found
}

/// The callback failure the error `text` came from: its first marker.
pub fn first_id(text: &str) -> Option<u64> {
    markers(text).first().map(|(_, _, id)| *id)
}

/// `text` without callback failure markers.
pub fn strip(text: &str) -> Cow<'_, str> {
    let found = markers(text);
    if found.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut clean = String::with_capacity(text.len());
    let mut from = 0;
    for (start, end, _) in found {
        clean.push_str(&text[from..start]);
        from = end;
    }
    clean.push_str(&text[from..]);
    Cow::Owned(clean)
}

/// `text` without callback failure markers, reusing the allocation when it has none.
pub fn strip_owned(text: String) -> String {
    match strip(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(clean) => clean,
    }
}

/// The error `text` without markers, and the callback failure it came from (its first marker).
pub fn split(text: String) -> (String, Option<u64>) {
    let id = first_id(&text);
    (strip_owned(text), id)
}

/// `to` tagged with the callback failure `from` came from, if any: an error Rust derives from a
/// failed callback's error (a policy callback that failed closed) names that callback.
pub fn carry(from: &str, to: String) -> String {
    tag_optional(first_id(from), to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_travels_through_wrapping_and_json_and_is_removed() {
        let tagged = tag(42, "boom");
        let wrapped = format!(
            "Step 'a' failed: {tagged}; compensation failures: {}",
            tag(7, "c")
        );
        assert_eq!(first_id(&wrapped), Some(42));
        let json = serde_json::json!({"message": wrapped}).to_string();
        let (clean, id) = split(json);
        assert_eq!(id, Some(42));
        let value: serde_json::Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(
            value["message"],
            "Step 'a' failed: boom; compensation failures: c"
        );
    }

    #[test]
    fn untagged_and_malformed_text_is_left_alone() {
        assert_eq!(split("plain".into()), ("plain".to_string(), None));
        let malformed = format!("{OPEN}x{CLOSE} {OPEN}12 {OPEN}{CLOSE}");
        assert_eq!(first_id(&malformed), None);
        assert_eq!(strip(&malformed), malformed);
        assert_eq!(carry("no marker", "denied".into()), "denied");
        assert_eq!(first_id(&carry(&tag(3, "x"), "denied".into())), Some(3));
        assert_eq!(tag_optional(None, "m"), "m");
    }
}

//! Output cap (B.2): the inline view of raw tool output and the 12,000-character cap.
//!
//! Units: raw output is bytes. The inline view decodes it as UTF-8 with invalid bytes replaced by
//! U+FFFD, treats `\r\n` as a line end and lets a lone `\r` start the current line over (progress
//! bars collapse to their final state). "Characters" are Unicode scalar values of that view.

use std::path::Path;

/// Output longer than this many characters is cut.
pub const OUTPUT_INLINE_LIMIT: usize = 12_000;
/// Characters kept from the start of an over-long output.
pub const OUTPUT_HEAD_CHARS: usize = 4_000;
/// Characters kept from the end of an over-long output.
pub const OUTPUT_TAIL_CHARS: usize = 8_000;

/// The inline view of raw output bytes.
pub fn inline_view(raw: &[u8]) -> String {
    let decoded = String::from_utf8_lossy(raw);
    if !decoded.contains('\r') {
        return decoded.into_owned();
    }
    let mut out = String::with_capacity(decoded.len());
    let mut lines = decoded.split('\n').peekable();
    while let Some(line) = lines.next() {
        // A line ending in `\r` is a `\r\n` end (the `\r` is dropped); within the line a lone
        // `\r` starts over, so only the last non-empty segment survives.
        let segment = line
            .split('\r')
            .rfind(|segment| !segment.is_empty())
            .unwrap_or("");
        out.push_str(segment);
        if lines.peek().is_some() {
            out.push('\n');
        }
    }
    out
}

/// Cut `view` to the cap: at most 12,000 characters stay as they are; more become the first 4,000,
/// the omission marker naming `full_output` and the last 8,000.
pub fn cap_view(view: &str, full_output: &Path) -> String {
    cap_view_with_reader(view, full_output, "read")
}

/// [`cap_view`] with the marker naming `reader`, the tool of the run that reads a stored output.
pub fn cap_view_with_reader(view: &str, full_output: &Path, reader: &str) -> String {
    let total = view.chars().count();
    if total <= OUTPUT_INLINE_LIMIT {
        return view.to_string();
    }
    let head_end = view
        .char_indices()
        .nth(OUTPUT_HEAD_CHARS)
        .map(|(index, _)| index)
        .unwrap_or(view.len());
    let tail_start = view
        .char_indices()
        .nth(total - OUTPUT_TAIL_CHARS)
        .map(|(index, _)| index)
        .unwrap_or(view.len());
    let omitted = total - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS;
    format!(
        "{}\n[… {omitted} characters omitted; full output: {} — use grep, sed -n or {reader} with offset to see more]\n{}",
        &view[..head_end],
        full_output.display(),
        &view[tail_start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carriage_returns_collapse_and_crlf_is_a_line_end() {
        assert_eq!(inline_view(b"a\r\nb\r\n"), "a\nb\n");
        let mut progress = String::new();
        for n in 0..50 {
            progress.push_str(&format!("{n}%\r"));
        }
        progress.push_str("done\n");
        assert_eq!(inline_view(progress.as_bytes()), "done\n");
        assert_eq!(inline_view(b"10%\r20%\r"), "20%");
        assert_eq!(inline_view(b"a\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn cap_boundaries() {
        let at = "x".repeat(OUTPUT_INLINE_LIMIT);
        assert_eq!(cap_view(&at, Path::new("/o")), at);
        let over: String = (0..12_001)
            .map(|n| char::from(b'a' + (n % 26) as u8))
            .collect();
        let capped = cap_view(&over, Path::new("/o"));
        assert!(capped.starts_with(&over[..4_000]));
        assert!(capped.ends_with(&over[12_001 - 8_000..]));
        assert!(capped.contains("[… 1 characters omitted; full output: /o — use grep"));
    }

    #[test]
    fn multibyte_text_counts_scalar_values() {
        let text = "é".repeat(12_000);
        assert_eq!(cap_view(&text, Path::new("/o")), text);
        let over = "é".repeat(12_002);
        let capped = cap_view(&over, Path::new("/o"));
        assert!(capped.contains("2 characters omitted"));
        assert!(capped.starts_with(&"é".repeat(4_000)));
    }
}

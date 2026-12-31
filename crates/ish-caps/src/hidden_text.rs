//! What was hidden from the model is not overwritten by it.
//!
//! A result shows [`REDACTED`] where a file holds a secret, or something that looks like one. A model that writes the
//! file back as it read it would put the mark in the place of the value. So a `write` or an `edit` that has more marks
//! than what it replaces is refused, wherever the file is: on this disk, in the user's editor or in a container.

use ish_data_plane::redact::REDACTED;
use std::io::Read;

const CHUNK_BYTES: usize = 1024 * 1024;

/// How often `text` has the mark.
pub fn marks(text: &str) -> usize {
    text.matches(REDACTED).count()
}

/// [`marks`] of a file of any size.
pub fn marks_in(mut file: impl Read) -> std::io::Result<usize> {
    // The end of a part may be the beginning of a mark; it is too short to hold one.
    let carried = REDACTED.len() - 1;
    let mut part = Vec::with_capacity(carried + CHUNK_BYTES);
    let mut found = 0;
    loop {
        let read = (&mut file)
            .take(CHUNK_BYTES as u64)
            .read_to_end(&mut part)?;
        if read == 0 {
            return Ok(found);
        }
        found += marks(&String::from_utf8_lossy(&part));
        part.drain(..part.len().saturating_sub(carried));
    }
}

const ADVICE: &str = "It stands for a value that was hidden from you and is still in the file. Leave that text as it \
                      is: use `edit` on the lines around it, or change the value itself with a command that does not \
                      need to show it.";

/// The refusal of a `write` of `content` to `path`, a file that has `held` marks now (none when there is no file).
pub fn refuse_write(path: &str, content: &str, held: usize) -> Result<(), String> {
    if marks(content) <= held {
        return Ok(());
    }
    Err(format!(
        "'{path}' was not written: the content has `{REDACTED}` where the file has other text. {ADVICE}"
    ))
}

/// The refusal of an edit that puts `new` in the place of `old`.
pub fn refuse_edit(old: &str, new: &str) -> Result<(), String> {
    if marks(new) <= marks(old) {
        return Ok(());
    }
    Err(format!(
        "new_string has `{REDACTED}` where old_string has not. {ADVICE}"
    ))
}

/// What to add to the message that `old` is not in the file.
pub fn why_not_found(old: &str) -> String {
    match marks(old) {
        0 => String::new(),
        _ => format!("\nold_string has `{REDACTED}`. {ADVICE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_across_two_parts_of_a_file_is_counted_once() {
        for before in CHUNK_BYTES - REDACTED.len() - 1..=CHUNK_BYTES + 1 {
            let text = format!("{}{REDACTED}{REDACTED}.", "x".repeat(before));
            assert_eq!(marks_in(text.as_bytes()).unwrap(), 2, "{before}");
        }
        assert_eq!(marks_in(&b""[..]).unwrap(), 0);
    }
}

//! Output cap: the inline view of raw tool output and the 12,000-character cap.
//!
//! Units: raw output is bytes. The inline view decodes it as UTF-8 with invalid bytes replaced by
//! U+FFFD, treats `\r\n` as a line end and lets a lone `\r` start the current line over (progress
//! bars collapse to their final state). "Characters" are Unicode scalar values of that view.

use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// Output longer than this many characters is cut.
pub const OUTPUT_INLINE_LIMIT: usize = 12_000;
/// Characters kept from the start of an over-long output.
pub const OUTPUT_HEAD_CHARS: usize = 4_000;
/// Characters kept from the end of an over-long output.
pub const OUTPUT_TAIL_CHARS: usize = 8_000;

/// The stored outputs that cut views named lately: the path, and the digest of all that was stored there.
static STORED: Mutex<VecDeque<(String, String)>> = Mutex::new(VecDeque::new());
/// As many are kept: a result is compared with the few before it.
const STORED_KEPT: usize = 1024;

/// A cut view is about to name `path`, where `whole` is stored.
pub(crate) fn note_stored(path: &str, whole: &[u8]) {
    note_digest(path, Sha256::digest(whole).as_slice());
}

fn note_digest(path: &str, digest: &[u8]) {
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut stored = STORED.lock().unwrap_or_else(PoisonError::into_inner);
    if stored.len() == STORED_KEPT {
        stored.pop_front();
    }
    stored.push_back((path.to_string(), format!("sha256:{hex}")));
}

/// `text` with each stored output's path, which differs from call to call, replaced by the digest of the whole
/// output: two calls that gave the same output give the same text.
pub fn without_stored_paths(text: &str) -> Cow<'_, str> {
    let stored = STORED.lock().unwrap_or_else(PoisonError::into_inner);
    let mut same = Cow::Borrowed(text);
    for (path, digest) in stored.iter() {
        if same.contains(path.as_str()) {
            same = Cow::Owned(same.replace(path.as_str(), digest));
        }
    }
    same
}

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
    note_stored(&full_output.display().to_string(), view.as_bytes());
    marked(
        &view[..head_end],
        omitted,
        full_output,
        reader,
        &view[tail_start..],
    )
}

fn marked(head: &str, omitted: usize, full_output: &Path, reader: &str, tail: &str) -> String {
    format!(
        "{head}\n[… {omitted} characters omitted; full output: {} — use grep, sed -n or {reader} with offset to see more]\n{tail}",
        full_output.display(),
    )
}

/// The capped inline view of a stored output file, as [`cap_view_with_reader`] of [`inline_view`] of its bytes
/// gives it, with the file's size and the view's length in characters.
pub struct FileView {
    pub text: String,
    pub chars: usize,
    pub bytes: u64,
}

/// A stored output shorter than this is read whole and cut in memory; a longer one is read in pieces.
const WHOLE_FILE_BYTES: usize = 1024 * 1024;

/// [`FileView`] of the file at `path`. A file of [`WHOLE_FILE_BYTES`] or more is read once from start to end in
/// pieces: memory use is bounded by the cap, not by the file, however much a command printed.
pub fn cap_file(path: &Path, reader: &str) -> std::io::Result<FileView> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    // Of its full size from the start: a vector grown by reading would hold twice that.
    let mut start = Vec::with_capacity(WHOLE_FILE_BYTES);
    (&mut file)
        .take(WHOLE_FILE_BYTES as u64)
        .read_to_end(&mut start)?;
    if start.len() < WHOLE_FILE_BYTES {
        let view = inline_view(&start);
        return Ok(FileView {
            text: cap_view_with_reader(&view, path, reader),
            chars: view.chars().count(),
            bytes: start.len() as u64,
        });
    }
    cap_read(
        std::io::Cursor::new(start).chain(file),
        64 * 1024,
        path,
        reader,
    )
}

fn cap_read(
    mut input: impl std::io::Read,
    piece: usize,
    full_output: &Path,
    reader: &str,
) -> std::io::Result<FileView> {
    let mut view = Viewer::default();
    let mut buf = vec![0u8; piece + 4];
    // Bytes of a character cut by the end of the previous piece (at most 3).
    let mut carried = 0usize;
    let mut bytes = 0u64;
    let mut digest = Sha256::new();
    loop {
        let n = loop {
            match input.read(&mut buf[carried..]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => break r?,
            }
        };
        bytes += n as u64;
        digest.update(&buf[carried..carried + n]);
        let end = n == 0;
        let filled = carried + n;
        let mut at = 0;
        carried = 0;
        while at < filled {
            match std::str::from_utf8(&buf[at..filled]) {
                Ok(text) => {
                    view.text(text);
                    at = filled;
                }
                Err(e) => {
                    let valid = at + e.valid_up_to();
                    view.text(std::str::from_utf8(&buf[at..valid]).unwrap_or_default());
                    match e.error_len() {
                        Some(len) => {
                            view.text("\u{fffd}");
                            at = valid + len;
                        }
                        // Cut by the end of this piece: completed by the next one, or, at the end of the file,
                        // one replacement character (as `String::from_utf8_lossy` gives it).
                        None if end => {
                            view.text("\u{fffd}");
                            at = filled;
                        }
                        None => {
                            carried = filled - valid;
                            buf.copy_within(valid..filled, 0);
                            at = filled;
                        }
                    }
                }
            }
        }
        if end {
            break;
        }
    }
    let line = view.line_end();
    view.all.append(&line);
    let all = view.all;
    let text = if all.count <= OUTPUT_INLINE_LIMIT {
        all.head
    } else {
        let head_end = all
            .head
            .char_indices()
            .nth(OUTPUT_HEAD_CHARS)
            .map_or(all.head.len(), |(index, _)| index);
        note_digest(&full_output.display().to_string(), &digest.finalize());
        marked(
            &all.head[..head_end],
            all.count - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS,
            full_output,
            reader,
            all.last(),
        )
    };
    Ok(FileView {
        text,
        chars: all.count,
        bytes,
    })
}

/// A text known by its length, its first [`OUTPUT_INLINE_LIMIT`] characters and (at least) its last
/// [`OUTPUT_TAIL_CHARS`].
#[derive(Default)]
struct Kept {
    count: usize,
    head: String,
    head_chars: usize,
    /// The text's end: its last `tail_chars` characters, never fewer than [`OUTPUT_TAIL_CHARS`] (or all of it).
    tail: String,
    tail_chars: usize,
}

impl Kept {
    fn push_str(&mut self, s: &str) {
        let n = s.chars().count();
        if self.head_chars < OUTPUT_INLINE_LIMIT {
            let take = (OUTPUT_INLINE_LIMIT - self.head_chars).min(n);
            let end = s
                .char_indices()
                .nth(take)
                .map_or(s.len(), |(index, _)| index);
            self.head.push_str(&s[..end]);
            self.head_chars += take;
        }
        if n >= OUTPUT_TAIL_CHARS {
            self.tail.clear();
            self.tail.push_str(&s[last_chars(s, OUTPUT_TAIL_CHARS)..]);
            self.tail_chars = OUTPUT_TAIL_CHARS;
        } else {
            self.tail.push_str(s);
            self.tail_chars += n;
            if self.tail_chars > 2 * OUTPUT_TAIL_CHARS {
                self.tail.drain(..last_chars(&self.tail, OUTPUT_TAIL_CHARS));
                self.tail_chars = OUTPUT_TAIL_CHARS;
            }
        }
        self.count += n;
    }

    fn append(&mut self, other: &Kept) {
        if other.count == other.head_chars {
            // All of it is known.
            let head = other.head.clone();
            self.push_str(&head);
            return;
        }
        let room = OUTPUT_INLINE_LIMIT - self.head_chars.min(OUTPUT_INLINE_LIMIT);
        let end = other
            .head
            .char_indices()
            .nth(room)
            .map_or(other.head.len(), |(index, _)| index);
        self.head.push_str(&other.head[..end]);
        self.head_chars += room.min(other.head_chars);
        // Longer than the cap, so its tail is a whole tail.
        self.tail.clone_from(&other.tail);
        self.tail_chars = other.tail_chars;
        self.count += other.count;
    }

    /// The last [`OUTPUT_TAIL_CHARS`] characters.
    fn last(&self) -> &str {
        &self.tail[last_chars(&self.tail, OUTPUT_TAIL_CHARS)..]
    }
}

/// Where the last `n` characters of `s` start (0 when it has fewer).
fn last_chars(s: &str, n: usize) -> usize {
    s.char_indices()
        .rev()
        .nth(n - 1)
        .map_or(0, |(index, _)| index)
}

/// [`inline_view`] as a stream: the view so far, and the current line's last non-empty `\r` segment.
#[derive(Default)]
struct Viewer {
    all: Kept,
    segment: Kept,
    last: Option<Kept>,
}

impl Viewer {
    fn text(&mut self, s: &str) {
        let find = |from: usize, c: char| s[from..].find(c).map(|at| from + at);
        // What is left of `s` starts at `from`; the next `\r` and `\n` in it (each byte is searched once).
        let mut from = 0;
        let (mut cr, mut lf) = (find(0, '\r'), find(0, '\n'));
        loop {
            // At the start of a line: the whole lines before the next `\r` are their own view, taken at once.
            if self.segment.count == 0 && self.last.is_none() {
                if let Some(end) = s[from..cr.unwrap_or(s.len())].rfind('\n') {
                    self.all.push_str(&s[from..=from + end]);
                    from += end + 1;
                    lf = find(from, '\n');
                }
            }
            let at = match (cr, lf) {
                (Some(a), Some(b)) => a.min(b),
                (Some(at), None) | (None, Some(at)) => at,
                (None, None) => break,
            };
            self.segment.push_str(&s[from..at]);
            from = at + 1;
            if cr == Some(at) {
                if self.segment.count > 0 {
                    self.last = Some(std::mem::take(&mut self.segment));
                }
                cr = find(from, '\r');
            } else {
                let line = self.line_end();
                self.all.append(&line);
                self.all.push_str("\n");
                lf = find(from, '\n');
            }
        }
        self.segment.push_str(&s[from..]);
    }

    /// The line just ended: its last non-empty segment.
    fn line_end(&mut self) -> Kept {
        let segment = std::mem::take(&mut self.segment);
        let last = self.last.take();
        if segment.count > 0 {
            segment
        } else {
            last.unwrap_or_default()
        }
    }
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

    /// The view of a file, built piece by piece, is the view of its bytes, wherever the pieces are cut.
    #[test]
    fn a_files_view_read_in_pieces_is_the_view_of_its_bytes() {
        let path = Path::new("/o");
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet: [&[u8]; 9] = [
            b"a",
            b"\r",
            b"\n",
            b"\r\n",
            "\u{e9}".as_bytes(),
            "\u{1f600}".as_bytes(),
            b"\xff",
            b"\xe2\x82",
            b"xyz",
        ];
        let mut cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"\r".to_vec(),
            b"\n".to_vec(),
            b"a\r\r\n".to_vec(),
            b"\xf0\x9f".to_vec(),
            "x".repeat(OUTPUT_INLINE_LIMIT).into_bytes(),
            "x".repeat(OUTPUT_INLINE_LIMIT + 1).into_bytes(),
            "\u{e9}".repeat(12_002).into_bytes(),
            format!("{}\r{}\n", "p".repeat(20_000), "q".repeat(9_000)).into_bytes(),
            format!("{}\r\r", "p".repeat(20_000)).into_bytes(),
        ];
        for _ in 0..200 {
            let len = (next() % if next() % 2 == 0 { 3_000 } else { 30_000 }) as usize;
            let mut case = Vec::new();
            while case.len() < len {
                let piece = alphabet[(next() % alphabet.len() as u64) as usize];
                let times = if next() % 8 == 0 { next() % 3_000 } else { 1 } as usize;
                for _ in 0..times {
                    case.extend_from_slice(piece);
                }
            }
            cases.push(case);
        }
        for case in &cases {
            let expected = cap_view_with_reader(&inline_view(case), path, "read");
            let chars = inline_view(case).chars().count();
            for piece in [1, 2, 3, 7, 4096] {
                // Every cut, on the shorter cases.
                if piece < 7 && case.len() > 3_000 {
                    continue;
                }
                let got = cap_read(&case[..], piece, path, "read").unwrap();
                assert_eq!(got.bytes, case.len() as u64);
                assert_eq!(got.chars, chars);
                assert!(
                    got.text == expected,
                    "piece {piece}, case of {} bytes",
                    case.len()
                );
            }
        }
    }
    /// A stored output's view is the same text whether the file is short enough to be read whole or is read in
    /// pieces: on both sides of that size, with a character cut by it and `\r` lines and multi-byte characters
    /// where the view is cut.
    #[test]
    fn a_files_view_is_the_same_on_both_sides_of_the_whole_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let head = format!("{}\u{e9}\u{1f600}0%\r50%\rdone\r\n", "h".repeat(3_998));
        let tail = format!("\n1%\r2%\r\u{e9}{}\u{1f600}\n", "t".repeat(7_997));
        let same = |raw: &[u8], what: &str| {
            std::fs::write(&path, raw).unwrap();
            let view = inline_view(raw);
            let got = cap_file(&path, "read").unwrap();
            assert_eq!(got.bytes, raw.len() as u64, "{what}");
            assert_eq!(got.chars, view.chars().count(), "{what}");
            assert!(
                got.text == cap_view_with_reader(&view, &path, "read"),
                "{what}"
            );
        };
        // A file one byte under the size (cut in memory), of the size, and one byte over (cut in pieces).
        for size in [WHOLE_FILE_BYTES - 1, WHOLE_FILE_BYTES, WHOLE_FILE_BYTES + 1] {
            let mut raw = head.clone().into_bytes();
            raw.resize(size - tail.len(), b'm');
            raw.extend_from_slice(tail.as_bytes());
            assert_eq!(raw.len(), size);
            same(&raw, &format!("{size} bytes"));
        }
        // A four-byte character at each place over the byte where the first read of a larger file ends: from
        // ending there to starting there.
        for before in 0..=4 {
            let mut raw = head.clone().into_bytes();
            raw.resize(WHOLE_FILE_BYTES - before, b'm');
            raw.extend_from_slice("\u{1f600}".as_bytes());
            raw.extend_from_slice(tail.as_bytes());
            same(
                &raw,
                &format!("{before} bytes of the character before the cut"),
            );
        }
    }
}

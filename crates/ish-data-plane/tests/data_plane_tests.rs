use ish_data_plane::{BlobTable, ObjectTable};

#[test]
fn test_object_table_roundtrip() {
    let table = ObjectTable::new();
    let handle = table.store(b"hello").unwrap();
    assert!(handle.starts_with("$DATA:"));
    assert_eq!(table.get(&handle).unwrap(), b"hello");
}

#[test]
fn test_blob_table_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let table = BlobTable::new(Some(dir.path()));
    let handle = table.store(b"world").unwrap();
    assert!(handle.starts_with("$BLOB:"));
    assert_eq!(table.get(&handle).unwrap(), b"world");
}

/// A secret shorter than eight bytes is masked where it is a word of its own, and no longer word
/// that holds it is touched, by every masker alike.
#[test]
fn a_short_secret_matches_a_whole_token_only() {
    use ish_data_plane::redact::{Redactor, StreamRedactor};
    use ish_data_plane::SecretMasker;

    let text = "key x, model x-large in box_x: \"x\" (x) k=x\\nx %3Dx x.";
    let want = "key [redacted], model x-large in box_x: \"[redacted]\" ([redacted]) \
                k=[redacted]\\n[redacted] %3D[redacted] [redacted].";
    let redactor = Redactor::new(["x".to_string()]);
    assert_eq!(redactor.mask(text), want);
    assert_eq!(redactor.mask_cut(text), want);

    let masked = SecretMasker::new(vec!["none".into()]).mask("nonexistent is none");
    assert!(masked.starts_with("nonexistent is [SECRET:"), "{masked}");

    // streamed in any two parts, or letter by letter, it is what the whole text is
    let text = "the fox has x and xylem, ax x";
    let want = "the fox has [redacted] and xylem, ax [redacted]";
    let mut cuts: Vec<Vec<&str>> = (0..=text.len())
        .map(|at| vec![&text[..at], &text[at..]])
        .collect();
    cuts.push(text.split_inclusive(|_| true).collect());
    for parts in cuts {
        let mut stream = StreamRedactor::new(&redactor);
        let mut shown: String = parts.iter().map(|part| stream.push(part)).collect();
        shown.push_str(&stream.finish());
        assert_eq!(shown, want, "{parts:?}");
    }

    // eight bytes and more are found inside a word too
    let long = Redactor::new(["abcdefgh".to_string()]);
    assert_eq!(long.mask("xxabcdefghyy"), "xx[redacted]yy");
}

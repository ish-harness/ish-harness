use ish_data_plane::{BlobTable, ObjectTable};

#[test]
fn test_object_table_roundtrip() {
    let table = ObjectTable::new();
    let handle = table.store(b"hello");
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

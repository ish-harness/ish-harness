use ish_context::Bm25Index;

#[test]
fn test_bm25_index_basic() {
    let index = Bm25Index::default();
    index.add_document("The quick brown fox jumps over the lazy dog");
    let results = index.search("fox", 5);
    assert!(!results.is_empty());
}

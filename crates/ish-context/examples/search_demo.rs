use ish_context::Bm25Index;

fn main() {
    let index = Bm25Index::default();
    index.add_document("Antigravity coding assistant with Rust engine");
    let hits = index.search("assistant", 10);
    println!("Found {} search hits", hits.len());
}

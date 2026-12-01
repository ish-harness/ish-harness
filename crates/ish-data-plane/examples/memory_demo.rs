use ish_data_plane::ObjectTable;

fn main() {
    let table = ObjectTable::new();
    let handle = table.store(b"sample payload");
    println!("Stored object handle: {handle}");
}

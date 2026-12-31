use ish_data_plane::ObjectTable;

fn main() {
    let table = ObjectTable::new();
    let handle = table.store(b"sample payload").expect("within the capacity");
    println!("Stored object handle: {handle}");
}

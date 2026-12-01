use ish_storage::SqliteWalLogger;

fn main() {
    let db = std::env::temp_dir().join("ish_demo.db");
    let _logger = SqliteWalLogger::new(&db).unwrap();
    println!("Database initialized at {}", db.display());
    let _ = std::fs::remove_file(db);
}

use ish_storage::SqliteWalLogger;

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ish_demo.db");
    let _logger = SqliteWalLogger::new(&db).unwrap();
    println!("Database initialized at {}", db.display());
}

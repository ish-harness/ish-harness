use ish_storage::SqliteWalLogger;

#[test]
fn test_sqlite_wal_logger_creation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let logger = SqliteWalLogger::new(&db_path).unwrap();
    assert!(db_path.exists());
    drop(logger);
}

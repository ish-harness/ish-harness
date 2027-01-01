use super::*;
use serde_json::json;

/// The database of the tests that need a server, e.g. `postgres://postgres:secret@127.0.0.1:5432/ish`.
/// Without it nothing is asked of a server that may be here.
const URL: &str = "ISH_TEST_POSTGRES_URL";

fn failure(dsn: &str) -> String {
    match PostgresConnector::open(dsn) {
        Ok(_) => panic!("opened"),
        Err(error) => error,
    }
}

#[test]
fn only_postgres_schemes_are_postgres() {
    assert!(is_postgres_dsn("postgres://u@h/d"));
    assert!(is_postgres_dsn("PostgreSQL://h/d"));
    for other in ["sqlite:///a.db", "mysql://h/d", "postgres.db", ":memory:"] {
        assert!(!is_postgres_dsn(other), "{other}");
    }
}

#[test]
fn no_failure_to_open_repeats_the_password() {
    for dsn in [
        "postgres://user:hunter%32secret@127.0.0.1:1/db",
        "postgres://127.0.0.1:1/db?user=u&password=hunter2secret",
        "postgres://user:hunter2secret@[bad/db",
        "postgres://user:hunter2secret@127.0.0.1:1/db?sslmode=verify-full",
        "postgres://user:hunter2secret@host.invalid/db",
    ] {
        let error = failure(dsn);
        assert!(!error.contains("hunter"), "{error}");
    }
}

#[test]
fn a_server_keeps_records_across_connections() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let collection = format!("test_{}", uuid::Uuid::new_v4().simple());
    let store = PostgresConnector::open(&url).unwrap();
    let first = json!({"session_id": "s", "revision": 1, "n": 2, "text": "a\u{0}b"});
    assert!(store.put_if(&collection, "b", first.clone(), None).unwrap());
    assert!(!store.put_if(&collection, "b", json!({}), None).unwrap());
    let next = json!({"session_id": "s", "revision": 2, "n": 2});
    assert!(!store
        .put_if(&collection, "b", next.clone(), Some(7))
        .unwrap());
    assert!(!store
        .put_if(&collection, "absent", next.clone(), Some(1))
        .unwrap());
    assert!(store
        .put_if(&collection, "b", next.clone(), Some(1))
        .unwrap());
    // members keep their order and a number its digits
    let exact: Value = serde_json::from_str(r#"{"z":1.10,"a":123456789012345678901}"#).unwrap();
    store.put(&collection, "a", exact.clone()).unwrap();

    let again = PostgresConnector::open(&url).unwrap();
    assert_eq!(
        again.get(&collection, "a").unwrap().map(|v| v.to_string()),
        Some(exact.to_string())
    );
    let of_session = BTreeMap::from([("session_id".to_string(), json!("s"))]);
    let found = again
        .query(&collection, &of_session, None, false, None)
        .unwrap();
    assert_eq!(found, vec![next.clone()]);
    let all = again
        .query(&collection, &BTreeMap::new(), None, false, None)
        .unwrap();
    assert_eq!(all, vec![exact, next]);

    // a connection the server dropped while it was idle is opened again
    let mut admin = Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid()",
            &[],
        )
        .unwrap();
    std::thread::sleep(IDLE_CHECK);
    assert!(again.delete(&collection, "a").unwrap());
    assert!(!again.delete(&collection, "a").unwrap());
    assert!(again.delete(&collection, "b").unwrap());
}

#[test]
fn a_database_with_newer_tables_is_refused() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let schema = format!("test_{}", uuid::Uuid::new_v4().simple());
    let mut admin = Client::connect(&url, postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {schema}.ish_meta (version integer NOT NULL); \
             INSERT INTO {schema}.ish_meta VALUES (2)"
        ))
        .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let error = failure(&format!(
        "{url}{separator}options=-c%20search_path%3D{schema}"
    ));
    admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
    assert!(error.contains("version 2"), "{error}");
}

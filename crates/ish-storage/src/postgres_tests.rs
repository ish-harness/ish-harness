use super::*;
use postgres::Client;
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

    let separator = if url.contains('?') { '&' } else { '?' };
    let named = format!("{url}{separator}application_name={collection}");
    let again = PostgresConnector::open(&named).unwrap();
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
             WHERE application_name = $1",
            &[&collection],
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

#[test]
fn a_password_is_scrubbed_only_where_it_stands_as_a_value() {
    let dsn = "postgres://u:a@127.0.0.1/db";
    let passwords = ["a".to_string()];
    let plain = "a database cannot accept a connection";
    assert_eq!(scrub(plain.to_string(), dsn, &passwords), plain);
    for (text, scrubbed) in [
        ("bad password \"a\"", "bad password \"***\""),
        ("host u:a@h and password=a", "host u:***@h and password=***"),
        (&format!("cannot use {dsn}"), "cannot use ***"),
    ] {
        assert_eq!(scrub(text.to_string(), dsn, &passwords), scrubbed);
    }
}

#[test]
fn a_server_that_never_answers_fails_the_call() {
    // The system accepts the connection; nothing ever answers it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dsn = format!("postgres://u:p@127.0.0.1:{port}/db?sslmode=disable&connect_timeout=1");
    let started = Instant::now();
    let error = failure(&dsn);
    assert!(error.contains("no connection within 1s"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_call_without_an_answer_ends_and_the_next_one_works() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let store = PostgresConnector::open_waiting(&url, Duration::from_secs(2)).unwrap();
    let error = store
        .call(|session| {
            session.run(async |client| client.batch_execute("SELECT pg_sleep(20)").await)
        })
        .unwrap_err();
    assert!(error.contains("no answer within 2s"), "{error}");
    assert_eq!(store.get("test_absent", "a").unwrap(), None);
}

#[test]
fn long_keys_and_session_ids_work() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let collection = format!("test_{}", uuid::Uuid::new_v4().simple());
    let store = PostgresConnector::open(&url).unwrap();
    // Text that does not compress, longer than an index entry may be.
    let long: String = (0..2000)
        .map(|_| uuid::Uuid::new_v4().simple().to_string())
        .collect();
    for key in [long.clone(), format!("{long}x"), "a\u{0}b".to_string()] {
        let record = json!({"session_id": key, "revision": 1});
        assert!(store
            .put_if(&collection, &key, record.clone(), None)
            .unwrap());
        store.put(&collection, &key, record.clone()).unwrap();
        assert_eq!(store.get(&collection, &key).unwrap(), Some(record.clone()));
        let of_session = BTreeMap::from([("session_id".to_string(), json!(key))]);
        let found = store
            .query(&collection, &of_session, None, false, None)
            .unwrap();
        assert_eq!(found, vec![record]);
        assert!(store.delete_if(&collection, &key, 1).unwrap());
    }
}

#[test]
fn a_conditional_delete_keeps_a_newer_record() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let collection = format!("test_{}", uuid::Uuid::new_v4().simple());
    let store = PostgresConnector::open(&url).unwrap();
    assert!(!store.delete_if(&collection, "a", 1).unwrap());
    store
        .put(&collection, "a", json!({"revision": 2, "text": "a\u{0}b"}))
        .unwrap();
    assert!(!store.delete_if(&collection, "a", 1).unwrap());
    assert!(store.get(&collection, "a").unwrap().is_some());
    assert!(store.delete_if(&collection, "a", 2).unwrap());
}

#[test]
fn session_messages_load_in_the_order_they_were_saved() {
    let Ok(url) = std::env::var(URL) else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();
    let logger = crate::SqliteWalLogger::from_connector(
        std::sync::Arc::new(PostgresConnector::open(&url).unwrap()),
        crate::WalMode::DiskSync,
        16,
        crate::OverflowPolicy::Reject,
    );
    for (text, at) in [("first", 5.0), ("second", 1.0)] {
        let parts = [ish_data_plane::types::MessagePart::text(text)];
        logger
            .save_session_message(&session, "user", &parts, None, None, None, at)
            .unwrap();
    }
    let rows = logger.get_session_messages(&session).unwrap();
    let parts: Vec<_> = rows.into_iter().map(|row| row.1).collect();
    assert_eq!(
        parts,
        ["first", "second"].map(|text| vec![ish_data_plane::types::MessagePart::text(text)])
    );
}

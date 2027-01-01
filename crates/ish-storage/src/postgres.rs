//! The built-in PostgreSQL store: a [`StorageConnector`] a `postgres://` connection string opens.
//!
//! One table holds every collection, each record as its JSON text (`jsonb` would reorder members,
//! renumber and refuse `\u0000`). Opening creates what is missing and never alters or deletes.
//!
//! The connection string holds a password: it is never logged, and no error repeats it.

use crate::connector::{apply_query, StorageConnector};
use postgres::{Client, Config};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The version of the tables; a database with newer ones is not opened.
const VERSION: i32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection unused for this long is tried before the next call, so that one a server or a proxy
/// dropped meanwhile is opened again instead of failing that call.
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// The advisory lock that keeps two processes from creating the tables at once.
const SCHEMA_LOCK: i64 = 0x0069_7368_5f64_6231;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ish_records (
    collection text NOT NULL,
    key text NOT NULL,
    session_id text,
    record text NOT NULL,
    PRIMARY KEY (collection, key)
);
CREATE INDEX IF NOT EXISTS ish_records_session ON ish_records (collection, session_id);
";

/// Whether `dsn` names a PostgreSQL database.
pub fn is_postgres_dsn(dsn: &str) -> bool {
    dsn.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql")
    })
}

type Job = Box<dyn FnOnce(&mut Session) + Send>;

/// A store in a PostgreSQL database. Its client lives on a thread of its own, since the blocking
/// client may not be used inside an async runtime; calls run one at a time, in order.
pub struct PostgresConnector {
    jobs: mpsc::Sender<Job>,
}

struct Session {
    config: Config,
    secrets: Vec<String>,
    client: Option<Client>,
    used: Instant,
}

impl Session {
    fn describe(&self, error: &postgres::Error) -> String {
        // The server's message without its detail, which can quote stored values.
        let mut text = match error.as_db_error() {
            Some(server) => server.message().to_owned(),
            None => {
                let mut text = error.to_string();
                let mut cause = std::error::Error::source(error);
                while let Some(source) = cause {
                    text.push_str(": ");
                    text.push_str(&source.to_string());
                    cause = source.source();
                }
                text
            }
        };
        for secret in &self.secrets {
            text = text.replace(secret.as_str(), "***");
        }
        format!("PostgreSQL: {text}")
    }

    fn connect(&self) -> Result<Client, String> {
        let mut client = connect_tls(&self.config)?.map_err(|error| self.describe(&error))?;
        // A statement that never ends would hold every later call; a timeout of the database's own wins.
        client
            .batch_execute(
                "SELECT set_config('statement_timeout', '30s', false) \
                 WHERE current_setting('statement_timeout') = '0'",
            )
            .map_err(|error| self.describe(&error))?;
        Ok(client)
    }

    /// The connection, opened again when it was lost. A statement that failed is not repeated.
    fn client(&mut self) -> Result<&mut Client, String> {
        let idle = self.used.elapsed() >= IDLE_CHECK;
        let lost = match &mut self.client {
            Some(client) => {
                client.is_closed() || (idle && client.is_valid(CONNECT_TIMEOUT).is_err())
            }
            None => true,
        };
        if lost {
            self.client = None;
            self.client = Some(self.connect()?);
        }
        self.used = Instant::now();
        self.client
            .as_mut()
            .ok_or_else(|| "PostgreSQL: not connected".into())
    }

    fn run<T>(
        &mut self,
        work: impl FnOnce(&mut Client) -> Result<T, postgres::Error>,
    ) -> Result<T, String> {
        let result = work(self.client()?);
        result.map_err(|error| self.describe(&error))
    }

    fn create_tables(&mut self) -> Result<(), String> {
        let found = self.run(|client| {
            let mut transaction = client.transaction()?;
            transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK])?;
            let exists: bool = transaction
                .query_one("SELECT to_regclass('ish_meta') IS NOT NULL", &[])?
                .get(0);
            let mut version = None;
            if exists {
                version = transaction
                    .query_opt("SELECT max(version) FROM ish_meta", &[])?
                    .and_then(|row| row.get::<_, Option<i32>>(0));
            } else {
                transaction.batch_execute("CREATE TABLE ish_meta (version integer NOT NULL)")?;
            }
            // Tables in place need no right to create any.
            if version.is_none() {
                transaction.batch_execute(SCHEMA)?;
                transaction.execute("INSERT INTO ish_meta VALUES ($1)", &[&VERSION])?;
            }
            transaction.commit()?;
            Ok(version)
        })?;
        match found {
            Some(version) if version > VERSION => Err(format!(
                "PostgreSQL: the ish tables have version {version}, newer than this release reads ({VERSION})"
            )),
            _ => Ok(()),
        }
    }
}

/// The outer error is the TLS library's, the inner one the connection's.
#[cfg(feature = "native-tls")]
fn connect_tls(config: &Config) -> Result<Result<Client, postgres::Error>, String> {
    let tls = native_tls::TlsConnector::new().map_err(|error| format!("PostgreSQL: {error}"))?;
    Ok(config.connect(postgres_native_tls::MakeTlsConnector::new(tls)))
}

#[cfg(all(feature = "rustls-tls", not(feature = "native-tls")))]
fn connect_tls(config: &Config) -> Result<Result<Client, postgres::Error>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[cfg(feature = "rustls-tls-native-roots")]
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("PostgreSQL: {error}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(config.connect(tokio_postgres_rustls::MakeRustlsConnect::new(tls)))
}

#[cfg(not(any(feature = "native-tls", feature = "rustls-tls")))]
fn connect_tls(config: &Config) -> Result<Result<Client, postgres::Error>, String> {
    Ok(config.connect(postgres::NoTls))
}

/// What no message may repeat: the password as the string writes it and as it is sent.
fn secrets_of(dsn: &str, config: &Config) -> Vec<String> {
    let rest = dsn.split_once("://").map_or("", |(_, rest)| rest);
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let written = address
        .rsplit_once('@')
        .and_then(|(user, _)| user.split_once(':'))
        .map(|(_, password)| password);
    let parameters = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("password="));
    let sent = config
        .get_password()
        .map(|password| String::from_utf8_lossy(password).into_owned());
    written
        .into_iter()
        .chain(parameters)
        .map(str::to_owned)
        .chain(sent)
        .filter(|secret| !secret.is_empty())
        .collect()
}

impl PostgresConnector {
    /// Connect to the database `dsn` names and create the tables it lacks.
    pub fn open(dsn: &str) -> Result<Self, String> {
        // The parser's own message can quote the string.
        let mut config: Config = dsn.parse().map_err(|_| {
            "invalid PostgreSQL connection string (sslmode is disable, prefer or require)"
                .to_string()
        })?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        let secrets = secrets_of(dsn, &config);
        let (jobs, received) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ish-postgres".into())
            .spawn(move || {
                let mut session = Session {
                    config,
                    secrets,
                    client: None,
                    used: Instant::now(),
                };
                for job in received {
                    job(&mut session);
                }
            })
            .map_err(|error| format!("PostgreSQL: cannot start the store's thread: {error}"))?;
        let connector = Self { jobs };
        connector.call(Session::create_tables)?;
        Ok(connector)
    }

    fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Session) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let stopped = || "PostgreSQL: the store's thread stopped".to_string();
        let (answer, answered) = mpsc::sync_channel(1);
        self.jobs
            .send(Box::new(move |session| {
                let _ = answer.send(work(session));
            }))
            .map_err(|_| stopped())?;
        answered.recv().map_err(|_| stopped())?
    }
}

fn decode(text: &str) -> Result<Value, String> {
    serde_json::from_str(text)
        .map_err(|error| format!("PostgreSQL: a stored record is not JSON: {error}"))
}

/// The `session_id` of a record, kept in a column of its own for the index.
fn session_of(record: &Value) -> Option<String> {
    record
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.contains('\0'))
        .map(str::to_owned)
}

const INSERT: &str =
    "INSERT INTO ish_records (collection, key, session_id, record) VALUES ($1, $2, $3, $4) \
     ON CONFLICT (collection, key) DO ";

impl StorageConnector for PostgresConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
        let (collection, key) = (collection.to_owned(), key.to_owned());
        let row = self.call(move |session| {
            session.run(|client| {
                client.query_opt(
                    "SELECT record FROM ish_records WHERE collection = $1 AND key = $2",
                    &[&collection, &key],
                )
            })
        })?;
        row.map(|row| decode(row.get(0))).transpose()
    }

    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
        let (collection, key) = (collection.to_owned(), key.to_owned());
        self.call(move |session| {
            let (of, text) = (session_of(&record), record.to_string());
            let sql = format!(
                "{INSERT}UPDATE SET session_id = excluded.session_id, record = excluded.record"
            );
            session.run(|client| client.execute(&sql, &[&collection, &key, &of, &text]))?;
            Ok(())
        })
    }

    fn put_if(
        &self,
        collection: &str,
        key: &str,
        record: Value,
        expected_revision: Option<u64>,
    ) -> Result<bool, String> {
        let (collection, key) = (collection.to_owned(), key.to_owned());
        self.call(move |session| {
            let (of, text) = (session_of(&record), record.to_string());
            let Some(expected) = expected_revision else {
                let sql = format!("{INSERT}NOTHING");
                let written =
                    session.run(|client| client.execute(&sql, &[&collection, &key, &of, &text]))?;
                return Ok(written == 1);
            };
            session.run(|client| {
                let mut transaction = client.transaction()?;
                let stored = transaction.query_opt(
                    "SELECT record FROM ish_records WHERE collection = $1 AND key = $2 FOR UPDATE",
                    &[&collection, &key],
                )?;
                let revision = stored.and_then(|row| {
                    serde_json::from_str::<Value>(row.get(0))
                        .ok()?
                        .get("revision")?
                        .as_u64()
                });
                if revision != Some(expected) {
                    return Ok(false);
                }
                transaction.execute(
                    "UPDATE ish_records SET session_id = $3, record = $4 \
                     WHERE collection = $1 AND key = $2",
                    &[&collection, &key, &of, &text],
                )?;
                transaction.commit()?;
                Ok(true)
            })
        })
    }

    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String> {
        let collection = collection.to_owned();
        let of = filters
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let rows = self.call(move |session| {
            session.run(|client| match &of {
                Some(of) => client.query(
                    "SELECT record FROM ish_records WHERE collection = $1 AND session_id = $2 \
                     ORDER BY key COLLATE \"C\"",
                    &[&collection, of],
                ),
                None => client.query(
                    "SELECT record FROM ish_records WHERE collection = $1 ORDER BY key COLLATE \"C\"",
                    &[&collection],
                ),
            })
        })?;
        let records = rows
            .iter()
            .map(|row| decode(row.get(0)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(apply_query(records, filters, order_by, descending, limit))
    }

    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        let (collection, key) = (collection.to_owned(), key.to_owned());
        self.call(move |session| {
            let removed = session.run(|client| {
                client.execute(
                    "DELETE FROM ish_records WHERE collection = $1 AND key = $2",
                    &[&collection, &key],
                )
            })?;
            Ok(removed == 1)
        })
    }
}

#[cfg(test)]
#[path = "postgres_tests.rs"]
mod tests;

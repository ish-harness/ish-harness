//! The built-in PostgreSQL store: a [`StorageConnector`] a `postgres://` connection string opens.
//!
//! One table holds every collection, each record as its JSON text (`jsonb` would reorder members,
//! renumber and refuse `\u0000`). Opening creates what is missing and never alters or deletes.
//! Keys are kept as bytes and indexed by their SHA-256, so a key of any length or content works.
//!
//! Every wait is bounded: a server that stops answering fails the call, the connection is closed and
//! the next call opens a new one.
//!
//! The connection string holds a password: it is never logged, and no error repeats it.

use crate::connector::{apply_query, StorageConnector};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio_postgres::{Client, Config};

/// The version of the tables; a database with newer ones is not opened.
const VERSION: i32 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one call waits for its answer, above the statement timeout so that a server which still
/// answers reports that one itself.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// A connection unused for this long is tried before the next call, so that one a server or a proxy
/// dropped meanwhile is opened again instead of failing that call.
const IDLE_CHECK: Duration = Duration::from_secs(5);
/// The advisory lock that keeps two processes from creating the tables at once.
const SCHEMA_LOCK: i64 = 0x0069_7368_5f64_6231;

/// `position` is the order the rows were first written in: session messages load by it.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ish_records (
    collection text NOT NULL,
    key_hash bytea NOT NULL,
    key bytea NOT NULL,
    session_hash bytea,
    position bigint GENERATED ALWAYS AS IDENTITY,
    record text NOT NULL,
    PRIMARY KEY (collection, key_hash)
);
CREATE INDEX IF NOT EXISTS ish_records_session ON ish_records (collection, session_hash);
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
    runtime: Rc<Runtime>,
    config: Config,
    dsn: String,
    passwords: Vec<String>,
    /// How long one call waits for its answer.
    wait: Duration,
    link: Option<Link>,
    used: Instant,
}

/// A connection. Dropping it closes the socket, even while an answer is still awaited.
struct Link {
    client: Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `text` without the connection string, and without a password where it is written as a value. A
/// password is not replaced wherever its letters happen to occur: a short one would mangle the message
/// and show itself by what is missing.
fn scrub(mut text: String, dsn: &str, passwords: &[String]) -> String {
    text = text.replace(dsn, "***");
    for password in passwords {
        for (before, after) in [("\"", "\""), ("'", "'"), (":", "@"), ("password=", "")] {
            text = text.replace(
                &format!("{before}{password}{after}"),
                &format!("{before}***{after}"),
            );
        }
    }
    text
}

impl Session {
    fn describe(&self, error: &tokio_postgres::Error) -> String {
        // The server's message without its detail, which can quote stored values.
        let text = match error.as_db_error() {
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
        format!("PostgreSQL: {}", scrub(text, &self.dsn, &self.passwords))
    }

    async fn connect(&self) -> Result<Link, String> {
        // The parser's own timeout covers the socket only, not a server that accepts and says nothing.
        let limit = self
            .config
            .get_connect_timeout()
            .copied()
            .unwrap_or(CONNECT_TIMEOUT);
        let link = tokio::time::timeout(limit, connect_tls(&self.config))
            .await
            .map_err(|_| {
                format!(
                    "PostgreSQL: no connection within {}s",
                    limit.as_secs().max(1)
                )
            })??
            .map_err(|error| self.describe(&error))?;
        // A statement that never ends would hold every later call; a timeout of the database's own wins.
        link.client
            .batch_execute(
                "SELECT set_config('statement_timeout', '30s', false) \
                 WHERE current_setting('statement_timeout') = '0'",
            )
            .await
            .map_err(|error| self.describe(&error))?;
        Ok(link)
    }

    /// Run `work` on the connection, opened again when it was lost. A statement that failed is not
    /// repeated. A call that is not answered in time drops the connection.
    fn run<T>(
        &mut self,
        work: impl AsyncFnOnce(&mut Client) -> Result<T, tokio_postgres::Error>,
    ) -> Result<T, String> {
        let idle = self.used.elapsed() >= IDLE_CHECK;
        let held = self.link.take();
        let runtime = self.runtime.clone();
        let (link, result) = runtime.block_on(async {
            let answered = tokio::time::timeout(self.wait, async {
                let mut link = match held {
                    Some(link)
                        if !link.client.is_closed() && (!idle || is_alive(&link.client).await) =>
                    {
                        link
                    }
                    _ => self.connect().await?,
                };
                let result = work(&mut link.client).await;
                let result = result.map_err(|error| self.describe(&error));
                Ok::<_, String>((link, result))
            })
            .await;
            match answered {
                Ok(Ok((link, result))) => (Some(link), result),
                Ok(Err(error)) => (None, Err(error)),
                Err(_) => (
                    None,
                    Err(format!(
                        "PostgreSQL: no answer within {}s; the connection is closed and the \
                         statement may or may not have run",
                        self.wait.as_secs().max(1)
                    )),
                ),
            }
        });
        self.link = link;
        self.used = Instant::now();
        result
    }

    fn create_tables(&mut self) -> Result<(), String> {
        let found = self.run(async |client| {
            let transaction = client.transaction().await?;
            transaction
                .execute("SELECT pg_advisory_xact_lock($1)", &[&SCHEMA_LOCK])
                .await?;
            let exists: bool = transaction
                .query_one("SELECT to_regclass('ish_meta') IS NOT NULL", &[])
                .await?
                .get(0);
            let mut version = None;
            if exists {
                version = transaction
                    .query_opt("SELECT max(version) FROM ish_meta", &[])
                    .await?
                    .and_then(|row| row.get::<_, Option<i32>>(0));
            } else {
                transaction
                    .batch_execute("CREATE TABLE ish_meta (version integer NOT NULL)")
                    .await?;
            }
            // Tables in place need no right to create any.
            if version.is_none() {
                transaction.batch_execute(SCHEMA).await?;
                transaction
                    .execute("INSERT INTO ish_meta VALUES ($1)", &[&VERSION])
                    .await?;
            }
            transaction.commit().await?;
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

async fn is_alive(client: &Client) -> bool {
    matches!(
        tokio::time::timeout(CONNECT_TIMEOUT, client.simple_query("")).await,
        Ok(Ok(_))
    )
}

/// Drive the connection on the store's runtime until it ends.
fn linked<S, T>(client: Client, connection: tokio_postgres::Connection<S, T>) -> Link
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // A connection that fails shows in the client's next call.
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    Link { client, task }
}

/// The outer error is the TLS library's, the inner one the connection's.
#[cfg(feature = "native-tls")]
async fn connect_tls(config: &Config) -> Result<Result<Link, tokio_postgres::Error>, String> {
    let tls = native_tls::TlsConnector::new().map_err(|error| format!("PostgreSQL: {error}"))?;
    let connected = config
        .connect(postgres_native_tls::MakeTlsConnector::new(tls))
        .await;
    Ok(connected.map(|(client, connection)| linked(client, connection)))
}

#[cfg(all(
    any(feature = "rustls-tls", feature = "rustls-tls-native-roots"),
    not(feature = "native-tls")
))]
async fn connect_tls(config: &Config) -> Result<Result<Link, tokio_postgres::Error>, String> {
    let mut roots = rustls::RootCertStore::empty();
    #[cfg(feature = "rustls-tls")]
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
    let connected = config
        .connect(tokio_postgres_rustls::MakeRustlsConnect::new(tls))
        .await;
    Ok(connected.map(|(client, connection)| linked(client, connection)))
}

#[cfg(not(any(
    feature = "native-tls",
    feature = "rustls-tls",
    feature = "rustls-tls-native-roots"
)))]
async fn connect_tls(config: &Config) -> Result<Result<Link, tokio_postgres::Error>, String> {
    let connected = config.connect(tokio_postgres::NoTls).await;
    Ok(connected.map(|(client, connection)| linked(client, connection)))
}

/// The password as the string writes it and as it is sent.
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
        Self::open_waiting(dsn, CALL_TIMEOUT)
    }

    fn open_waiting(dsn: &str, wait: Duration) -> Result<Self, String> {
        // The parser's own message can quote the string.
        let mut config: Config = dsn.parse().map_err(|_| {
            "invalid PostgreSQL connection string (sslmode is disable, prefer or require)"
                .to_string()
        })?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        let passwords = secrets_of(dsn, &config);
        let dsn = dsn.to_owned();
        let (jobs, received) = mpsc::channel::<Job>();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("PostgreSQL: cannot start the store's runtime: {error}"))?;
        std::thread::Builder::new()
            .name("ish-postgres".into())
            .spawn(move || {
                let mut session = Session {
                    runtime: Rc::new(runtime),
                    config,
                    dsn,
                    passwords,
                    wait,
                    link: None,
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

fn hash(text: &str) -> Vec<u8> {
    Sha256::digest(text.as_bytes()).to_vec()
}

/// The hash of the `session_id` of a record, kept in a column of its own for the index.
fn session_of(record: &Value) -> Option<Vec<u8>> {
    record.get("session_id").and_then(Value::as_str).map(hash)
}

const INSERT: &str = "INSERT INTO ish_records (collection, key_hash, key, session_hash, record) \
     VALUES ($1, $2, $3, $4, $5) ON CONFLICT (collection, key_hash) DO ";

const SELECT: &str = "SELECT record FROM ish_records WHERE collection = $1 AND key_hash = $2";

/// The revision of a stored record; one that names none has its first.
fn revision_of(text: &str) -> Option<u64> {
    let record = serde_json::from_str::<Value>(text).ok()?;
    Some(record.get("revision").and_then(Value::as_u64).unwrap_or(1))
}

impl StorageConnector for PostgresConnector {
    fn get(&self, collection: &str, key: &str) -> Result<Option<Value>, String> {
        let (collection, key_hash) = (collection.to_owned(), hash(key));
        let row = self.call(move |session| {
            session.run(async |client| client.query_opt(SELECT, &[&collection, &key_hash]).await)
        })?;
        row.map(|row| decode(row.get(0))).transpose()
    }

    fn put(&self, collection: &str, key: &str, record: Value) -> Result<(), String> {
        let (collection, key) = (collection.to_owned(), key.to_owned());
        self.call(move |session| {
            let (key_hash, key) = (hash(&key), key.into_bytes());
            let (of, text) = (session_of(&record), record.to_string());
            let sql = format!(
                "{INSERT}UPDATE SET session_hash = excluded.session_hash, record = excluded.record"
            );
            session.run(async |client| {
                client
                    .execute(&sql, &[&collection, &key_hash, &key, &of, &text])
                    .await
            })?;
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
            let (key_hash, key) = (hash(&key), key.into_bytes());
            let (of, text) = (session_of(&record), record.to_string());
            let Some(expected) = expected_revision else {
                let sql = format!("{INSERT}NOTHING");
                let written = session.run(async |client| {
                    client
                        .execute(&sql, &[&collection, &key_hash, &key, &of, &text])
                        .await
                })?;
                return Ok(written == 1);
            };
            session.run(async |client| {
                let transaction = client.transaction().await?;
                let stored = transaction
                    .query_opt(&format!("{SELECT} FOR UPDATE"), &[&collection, &key_hash])
                    .await?;
                let revision = stored.and_then(|row| {
                    serde_json::from_str::<Value>(row.get(0))
                        .ok()?
                        .get("revision")?
                        .as_u64()
                });
                if revision != Some(expected) {
                    return Ok(false);
                }
                transaction
                    .execute(
                        "UPDATE ish_records SET session_hash = $3, record = $4 \
                         WHERE collection = $1 AND key_hash = $2",
                        &[&collection, &key_hash, &of, &text],
                    )
                    .await?;
                transaction.commit().await?;
                Ok(true)
            })
        })
    }

    fn delete_if(
        &self,
        collection: &str,
        key: &str,
        expected_revision: u64,
    ) -> Result<bool, String> {
        let (collection, key_hash) = (collection.to_owned(), hash(key));
        self.call(move |session| loop {
            let stored = session
                .run(async |client| client.query_opt(SELECT, &[&collection, &key_hash]).await)?;
            let Some(text) = stored.map(|row| row.get::<_, String>(0)) else {
                return Ok(false);
            };
            if revision_of(&text) != Some(expected_revision) {
                return Ok(false);
            }
            // Conditional in the one statement: a record written since it was read stays, and
            // is read again.
            let removed = session.run(async |client| {
                client
                    .execute(
                        "DELETE FROM ish_records \
                         WHERE collection = $1 AND key_hash = $2 AND record = $3",
                        &[&collection, &key_hash, &text],
                    )
                    .await
            })?;
            if removed == 1 {
                return Ok(true);
            }
        })
    }

    fn keeps_save_order(&self) -> bool {
        true
    }

    /// Without `order_by`, session messages come in the order they were saved and other collections
    /// in the order of their keys.
    fn query(
        &self,
        collection: &str,
        filters: &BTreeMap<String, Value>,
        order_by: Option<&str>,
        descending: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, String> {
        let collection = collection.to_owned();
        let of = filters.get("session_id").and_then(Value::as_str).map(hash);
        let rows = self.call(move |session| {
            let order = if collection == "session_messages" {
                "position"
            } else {
                "key"
            };
            let of_session = if of.is_some() {
                " AND session_hash = $2"
            } else {
                ""
            };
            let sql = format!(
                "SELECT record FROM ish_records WHERE collection = $1{of_session} ORDER BY {order}"
            );
            session.run(async |client| match &of {
                Some(of) => client.query(&sql, &[&collection, of]).await,
                None => client.query(&sql, &[&collection]).await,
            })
        })?;
        let records = rows
            .iter()
            .map(|row| decode(row.get(0)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(apply_query(records, filters, order_by, descending, limit))
    }

    fn delete(&self, collection: &str, key: &str) -> Result<bool, String> {
        let (collection, key_hash) = (collection.to_owned(), hash(key));
        self.call(move |session| {
            let removed = session.run(async |client| {
                client
                    .execute(
                        "DELETE FROM ish_records WHERE collection = $1 AND key_hash = $2",
                        &[&collection, &key_hash],
                    )
                    .await
            })?;
            Ok(removed == 1)
        })
    }
}

#[cfg(test)]
#[path = "postgres_tests.rs"]
mod tests;

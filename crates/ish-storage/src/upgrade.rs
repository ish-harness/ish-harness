//! What is kept of a database before this release changes it: an untouched, consistent copy beside it,
//! `<file>.before-0.2.1`, with the permissions of the file. It is made once and never written again;
//! without it nothing is changed.

use rusqlite::backup::{Backup, StepResult};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, TransactionState};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What follows the database's file name in the name of the copy.
pub const COPY_SUFFIX: &str = ".before-0.2.1";
/// The table that says a database needs no copy: this release made it, or changed it and kept one.
const MARK: &str = "ish_upgrades";
const RELEASE: &str = "0.2.1";
/// What follows the copy's name while it is being made, before a random number.
const UNFINISHED: &str = ".unfinished-";
/// How long the copy waits for another process's lock.
const COPY_WAIT: Duration = Duration::from_secs(30);

/// Run `change`, which brings the schema of a database up to date, in one transaction that holds the
/// write lock: all of it is stored, or none. A database that already had tables and that `change`
/// alters is copied first ([`keep_copy`]); when the copy cannot be made, the database is not changed.
pub fn upgrade(
    conn: &mut Connection,
    change: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let waited: u64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
    let waited = Duration::from_millis(waited);
    // Another process may be upgrading the database, which takes longer than a caller waits for
    // ordinary work: until the database is marked, its lock is waited for as long as a copy is.
    conn.busy_timeout(waited.max(COPY_WAIT))?;
    let done = upgrade_patient(conn, waited, change);
    conn.busy_timeout(waited)?;
    done
}

fn upgrade_patient(
    conn: &mut Connection,
    waited: Duration,
    change: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    if is_marked(conn)? {
        conn.busy_timeout(waited)?;
    }
    // The copy, which another connection reads before the commit, must be of the database as it
    // was. In WAL mode pages the change spills from memory go to the log, which the other
    // connection does not read as committed. In other modes they would go into the file itself.
    let journal: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if journal.eq_ignore_ascii_case("wal") {
        return upgrade_locked(conn, change);
    }
    conn.pragma_update(None, "cache_spill", false)?;
    let done = upgrade_locked(conn, change);
    conn.pragma_update(None, "cache_spill", true)?;
    done
}

/// Whether this release made the database, or changed it and kept a copy.
fn is_marked(conn: &Connection) -> rusqlite::Result<bool> {
    let table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = ?1)",
        [MARK],
        |row| row.get(0),
    )?;
    Ok(table
        && conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM ish_upgrades WHERE release = ?1)",
            [RELEASE],
            |row| row.get(0),
        )?)
}

fn upgrade_locked(
    conn: &mut Connection,
    change: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = schema(&tx)?;
    let marked = is_marked(&tx)?;
    change(&tx)?;
    if !marked && schema(&tx)? != before {
        if !before.is_empty() {
            keep_copy(&tx).map_err(|error| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(format!(
                        "cannot keep a copy of the database before changing it, so it was not \
                         changed: {error}"
                    )),
                )
            })?;
        }
        tx.execute_batch("CREATE TABLE IF NOT EXISTS ish_upgrades(release TEXT PRIMARY KEY)")?;
        tx.execute(
            "INSERT OR IGNORE INTO ish_upgrades(release) VALUES (?1)",
            [RELEASE],
        )?;
    }
    tx.commit()
}

fn schema(conn: &Connection) -> rusqlite::Result<Vec<(String, String, Option<String>)>> {
    conn.prepare(
        "SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY type, name",
    )?
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
    .collect()
}

/// The file of `conn`; `None` for a database in memory.
fn file_of(conn: &Connection) -> Option<PathBuf> {
    conn.path()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(file);
    name.push(suffix);
    PathBuf::from(name)
}

/// Copy the database of `conn`, as it is committed, to `<file>.before-0.2.1`. An existing copy is
/// never written: when it holds something else (the database was restored and used again since), a
/// further one is made, `<file>.before-0.2.1.2` and so on.
///
/// A copy is made under the database's write lock: taken here, for as long as the copy takes, when `conn` does
/// not hold it. Fails when the lock cannot be had.
pub fn keep_copy(conn: &Connection) -> io::Result<()> {
    match file_of(conn) {
        Some(file) => under_write_lock(conn, || make_copy(&file)),
        None => Ok(()),
    }
}

/// Run `make` while `conn` holds the write lock of its database.
fn under_write_lock(conn: &Connection, make: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    if matches!(
        conn.transaction_state(Some("main")),
        Ok(TransactionState::Write)
    ) {
        return make();
    }
    if conn.is_autocommit() {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(io::Error::other)?;
        let made = make();
        // nothing was written
        let ended = conn.execute_batch("ROLLBACK").map_err(io::Error::other);
        return made.and(ended);
    }
    // In a transaction that only read so far: a write that changes nothing takes the lock until it ends.
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(io::Error::other)?;
    conn.pragma_update(None, "user_version", version)
        .map_err(io::Error::other)?;
    make()
}

/// [`keep_copy`] of `file`, with the write lock held.
fn make_copy(file: &Path) -> io::Result<()> {
    let first = with_suffix(file, COPY_SUFFIX);
    // Whoever holds the write lock is the only one making a copy, so an unfinished one is what a
    // killed process left.
    remove_unfinished(&first);
    let unfinished = with_suffix(
        &first,
        &format!("{UNFINISHED}{}", uuid::Uuid::new_v4().simple()),
    );
    let made = copy_to(file, &unfinished).and_then(|()| name_copy(&unfinished, &first));
    // Gone when it was renamed; otherwise what is left of it.
    let _ = std::fs::remove_file(&unfinished);
    made.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", first.display())))
}

/// Remove the unfinished copies of this database: the regular files named
/// `<file>.before-0.2.1.unfinished-<32 hexadecimal digits>`, and nothing else.
fn remove_unfinished(first: &Path) {
    let (Some(folder), Some(name)) = (first.parent(), first.file_name()) else {
        return;
    };
    let prefix = with_suffix(Path::new(name), UNFINISHED);
    let prefix = prefix.as_os_str().as_encoded_bytes();
    let folder = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let unfinished = name
            .as_encoded_bytes()
            .strip_prefix(prefix)
            .is_some_and(|id| {
                id.len() == 32 && id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
        // (the type of the entry itself: a link is not followed)
        if unfinished && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            // one that cannot be removed only takes room
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// [`keep_copy`], unless there is a copy already.
pub fn keep_first_copy(conn: &Connection) -> io::Result<()> {
    match file_of(conn) {
        Some(file) if !with_suffix(&file, COPY_SUFFIX).is_file() => under_write_lock(conn, || {
            // another process may have made it while this one waited for the lock
            if with_suffix(&file, COPY_SUFFIX).is_file() {
                return Ok(());
            }
            make_copy(&file)
        }),
        _ => Ok(()),
    }
}

fn copy_to(file: &Path, to: &Path) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let made = options.open(to)?;
    let source = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(io::Error::other)?;
    source.busy_timeout(COPY_WAIT).map_err(io::Error::other)?;
    let mut copy = Connection::open(to).map_err(io::Error::other)?;
    {
        let backup = Backup::new(&source, &mut copy).map_err(io::Error::other)?;
        let until = Instant::now() + COPY_WAIT;
        loop {
            match backup.step(1024).map_err(io::Error::other)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    return Err(io::Error::other(
                        "another process keeps the database locked",
                    ))
                }
            }
        }
    }
    copy.close().map_err(|(_, error)| io::Error::other(error))?;
    // the permissions of the database, which the umask and SQLite do not decide
    #[cfg(unix)]
    made.set_permissions(std::fs::metadata(file)?.permissions())?;
    made.sync_all()
}

/// Give the finished copy its name, without ever replacing a file.
fn name_copy(unfinished: &Path, first: &Path) -> io::Result<()> {
    for number in 1..1000 {
        let name = if number == 1 {
            first.to_path_buf()
        } else {
            with_suffix(first, &format!(".{number}"))
        };
        match std::fs::hard_link(unfinished, &name) {
            Ok(()) => return sync_folder(&name),
            Err(error) if name.symlink_metadata().is_ok() => {
                if same_content(unfinished, &name).unwrap_or(false) {
                    return Ok(());
                }
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            // a file system without hard links
            Err(_) => {
                std::fs::rename(unfinished, &name)?;
                return sync_folder(&name);
            }
        }
    }
    Err(io::Error::other(
        "there are too many copies beside the database",
    ))
}

fn sync_folder(file: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(folder) = file
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        std::fs::File::open(folder)?.sync_all()?;
    }
    let _ = file;
    Ok(())
}

/// Whether two database files hold the same schema and rows.
fn same_content(one: &Path, other: &Path) -> rusqlite::Result<bool> {
    let open = |file: &Path| Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE);
    let (one, other) = (open(one)?, open(other)?);
    let tables = schema(&one)?;
    if tables != schema(&other)? {
        return Ok(false);
    }
    for (kind, name, _) in &tables {
        if kind != "table" {
            continue;
        }
        let select = format!("SELECT * FROM \"{}\"", name.replace('"', "\"\""));
        let (mut left, mut right) = (one.prepare(&select)?, other.prepare(&select)?);
        let columns = left.column_count();
        let (mut left, mut right) = (left.query([])?, right.query([])?);
        loop {
            match (left.next()?, right.next()?) {
                (None, None) => break,
                (Some(a), Some(b)) => {
                    for column in 0..columns {
                        if a.get::<_, Value>(column)? != b.get::<_, Value>(column)? {
                            return Ok(false);
                        }
                    }
                }
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(file: &Path) -> Vec<String> {
        let conn = Connection::open(file).unwrap();
        let mut statement = conn.prepare("SELECT a FROM t ORDER BY a").unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn add_column(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch("ALTER TABLE t ADD COLUMN b TEXT")
    }

    fn old_database(folder: &Path) -> PathBuf {
        let file = folder.join("old.db");
        Connection::open(&file)
            .unwrap()
            .execute_batch("CREATE TABLE t(a TEXT); INSERT INTO t VALUES ('first')")
            .unwrap();
        file
    }

    #[test]
    fn the_database_is_copied_as_it_was_and_the_copy_is_never_written_again() {
        let folder = tempfile::tempdir().unwrap();
        let file = old_database(folder.path());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let original = std::fs::read(&file).unwrap();
        let copy = folder.path().join("old.db.before-0.2.1");

        let mut conn = Connection::open(&file).unwrap();
        upgrade(&mut conn, add_column).unwrap();
        let kept = std::fs::read(&copy).unwrap();
        assert_eq!(rows(&copy), ["first"]);
        assert!(schema(&Connection::open(&copy).unwrap()).unwrap()[0]
            .2
            .as_ref()
            .is_some_and(|sql| !sql.contains("b TEXT")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }

        // once more changes nothing and makes nothing
        upgrade(&mut conn, |_| Ok(())).unwrap();
        conn.execute("INSERT INTO t(a) VALUES ('later')", [])
            .unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), kept);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);
        drop(conn);

        // restoring is putting the copy in the database's place
        std::fs::copy(&copy, &file).unwrap();
        assert_eq!(rows(&file), ["first"]);
        assert_eq!(std::fs::read(&file).unwrap().len(), original.len());

        // used again by the earlier release and upgraded again: the first copy stays
        Connection::open(&file)
            .unwrap()
            .execute("INSERT INTO t VALUES ('second')", [])
            .unwrap();
        upgrade(&mut Connection::open(&file).unwrap(), add_column).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), kept);
        assert_eq!(
            rows(&folder.path().join("old.db.before-0.2.1.2")),
            ["first", "second"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_database_that_cannot_be_copied_is_not_changed() {
        let folder = tempfile::tempdir().unwrap();
        // a name so long that the file system takes it, but not the copy's
        let file = folder.path().join("o".repeat(240));
        std::fs::rename(old_database(folder.path()), &file).unwrap();
        let original = std::fs::read(&file).unwrap();
        let error = upgrade(&mut Connection::open(&file).unwrap(), add_column).unwrap_err();
        assert!(error.to_string().contains("it was not changed"), "{error}");
        assert_eq!(std::fs::read(&file).unwrap(), original);
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_change_larger_than_the_cache_spills_to_the_log_and_the_copy_holds_the_old_state() {
        let folder = tempfile::tempdir().unwrap();
        let file = old_database(folder.path());
        let old: Vec<String> = (0..200)
            .map(|n| format!("{n:04}{}", "a".repeat(2000)))
            .collect();
        let mut conn = Connection::open(&file).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute("DELETE FROM t", []).unwrap();
        for row in &old {
            conn.execute("INSERT INTO t VALUES (?1)", [row]).unwrap();
        }
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        conn.pragma_update(None, "cache_size", 10).unwrap();
        let log = folder.path().join("old.db-wal");
        upgrade(&mut conn, |conn| {
            add_column(conn)?;
            conn.execute_batch("UPDATE t SET a = 'new' || a")?;
            // Spilled before the commit, so the change was not all held in memory.
            assert!(std::fs::metadata(&log).unwrap().len() > 100_000);
            Ok(())
        })
        .unwrap();
        let copy = folder.path().join("old.db.before-0.2.1");
        assert_eq!(rows(&copy), old);
        assert!(!schema(&Connection::open(&copy).unwrap()).unwrap()[0]
            .2
            .as_ref()
            .unwrap()
            .contains("b TEXT"));
    }

    #[test]
    fn a_second_upgrade_waits_for_the_first_longer_than_its_busy_timeout() {
        let folder = tempfile::tempdir().unwrap();
        let file = old_database(folder.path());
        Connection::open(&file)
            .unwrap()
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        let (holds, is_held) = std::sync::mpsc::channel();
        let first = {
            let file = file.clone();
            std::thread::spawn(move || {
                upgrade(&mut Connection::open(file).unwrap(), |conn| {
                    add_column(conn)?;
                    holds.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(1500));
                    Ok(())
                })
            })
        };
        is_held.recv().unwrap();
        let mut conn = Connection::open(&file).unwrap();
        conn.busy_timeout(Duration::from_millis(50)).unwrap();
        upgrade(&mut conn, |_| Ok(())).unwrap();
        first.join().unwrap().unwrap();
        let kept: u64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 50, "the caller's own wait is left as it was");
    }

    #[test]
    fn the_unfinished_copies_of_a_killed_process_are_removed_and_nothing_else() {
        let folder = tempfile::tempdir().unwrap();
        let file = old_database(folder.path());
        let id = "0123456789abcdef0123456789abcdef";
        let put = |name: String| {
            std::fs::write(folder.path().join(&name), "x").unwrap();
            name
        };
        let left = put(format!("old.db.before-0.2.1.unfinished-{id}"));
        let others = [
            put(format!("other.db.before-0.2.1.unfinished-{id}")),
            put(format!("old.db.before-0.2.1.unfinished-{id}.bak")),
            put("old.db.before-0.2.1.unfinished-notes".to_string()),
            put("old.db.before-0.2.1.7".to_string()),
        ];
        let inner = folder
            .path()
            .join(format!("old.db.before-0.2.1.unfinished-{}", "f".repeat(32)));
        std::fs::create_dir(&inner).unwrap();
        upgrade(&mut Connection::open(&file).unwrap(), add_column).unwrap();
        assert!(!folder.path().join(left).exists());
        for name in others {
            assert!(folder.path().join(&name).exists(), "{name}");
        }
        assert!(inner.is_dir());
        assert_eq!(rows(&folder.path().join("old.db.before-0.2.1")), ["first"]);
    }

    #[test]
    fn a_new_database_gets_no_copy() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("new.db");
        let mut conn = Connection::open(&file).unwrap();
        upgrade(&mut conn, |conn| {
            conn.execute_batch("CREATE TABLE t(a TEXT)")
        })
        .unwrap();
        upgrade(&mut conn, add_column).unwrap();
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_copy_is_made_only_under_the_write_lock() {
        for journal in ["delete", "wal"] {
            let folder = tempfile::tempdir().unwrap();
            let file = old_database(folder.path());
            let copy = folder.path().join("old.db.before-0.2.1");
            let conn = Connection::open(&file).unwrap();
            conn.pragma_update(None, "journal_mode", journal).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            let writer = Connection::open(&file).unwrap();

            // another process writes, or makes a copy of its own
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            assert!(keep_first_copy(&conn).is_err(), "{journal}");
            assert!(!copy.exists(), "{journal}");
            writer.execute_batch("ROLLBACK").unwrap();

            // in a transaction that has read, the lock is taken and kept until the transaction ends
            conn.execute_batch("BEGIN; SELECT * FROM t").unwrap();
            keep_first_copy(&conn).unwrap();
            assert_eq!(rows(&copy), ["first"], "{journal}");
            writer.busy_timeout(Duration::ZERO).unwrap();
            assert!(
                writer.execute_batch("BEGIN IMMEDIATE").is_err(),
                "{journal}"
            );
            conn.execute_batch("COMMIT").unwrap();
            writer.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        }
    }
}

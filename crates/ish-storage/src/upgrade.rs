//! What is kept of a database before this release changes it: an untouched, consistent copy beside it,
//! `<file>.before-0.2.1`, with the permissions of the file. It is made once and never written again;
//! without it nothing is changed.

use rusqlite::backup::{Backup, StepResult};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What follows the database's file name in the name of the copy.
pub const COPY_SUFFIX: &str = ".before-0.2.1";
/// The table that says a database needs no copy: this release made it, or changed it and kept one.
const MARK: &str = "ish_upgrades";
const RELEASE: &str = "0.2.1";
/// How long the copy waits for another process's lock.
const COPY_WAIT: Duration = Duration::from_secs(30);

/// Run `change`, which brings the schema of a database up to date, in one transaction that holds the
/// write lock: all of it is stored, or none. A database that already had tables and that `change`
/// alters is copied first ([`keep_copy`]); when the copy cannot be made, the database is not changed.
pub fn upgrade(
    conn: &mut Connection,
    change: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    // Nothing of the change reaches the file before the commit, so the copy, which another
    // connection reads meanwhile, is of the database as it was, in every journal mode.
    conn.pragma_update(None, "cache_spill", false)?;
    let done = upgrade_locked(conn, change);
    conn.pragma_update(None, "cache_spill", true)?;
    done
}

fn upgrade_locked(
    conn: &mut Connection,
    change: impl FnOnce(&Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = schema(&tx)?;
    let marked = before.iter().any(|(_, name, _)| name == MARK)
        && tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM ish_upgrades WHERE release = ?1)",
            [RELEASE],
            |row| row.get(0),
        )?;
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
pub fn keep_copy(conn: &Connection) -> io::Result<()> {
    let Some(file) = file_of(conn) else {
        return Ok(());
    };
    let first = with_suffix(&file, COPY_SUFFIX);
    let unfinished = with_suffix(
        &first,
        &format!(".unfinished-{}", uuid::Uuid::new_v4().simple()),
    );
    let made = copy_to(&file, &unfinished).and_then(|()| name_copy(&unfinished, &first));
    // Gone when it was renamed; otherwise what is left of it.
    let _ = std::fs::remove_file(&unfinished);
    made.map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", first.display())))
}

/// [`keep_copy`], unless there is a copy already.
pub fn keep_first_copy(conn: &Connection) -> io::Result<()> {
    match file_of(conn) {
        Some(file) if !with_suffix(&file, COPY_SUFFIX).is_file() => keep_copy(conn),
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
}

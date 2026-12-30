use super::test_support::file_uri;
use super::*;

#[cfg(unix)]
mod unix {
    use super::super::test_support::{file_uri, with_umask_022};
    use super::super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn new_folder_is_0700_and_existing_folder_is_left_alone() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let existing = root.path().join("project");
            std::fs::create_dir(&existing).unwrap();
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
            create_private_dir_all(&existing).unwrap();
            assert_eq!(mode(&existing), 0o755);

            let fresh = root.path().join("a/b/ish");
            create_private_dir_all(&fresh).unwrap();
            assert_eq!(mode(&fresh), 0o700);
            // missing parents are not private folders of ish's own: default mode
            assert_eq!(mode(&root.path().join("a/b")), 0o755);
        });
    }

    /// Closing an ordinary descriptor of a database would drop the locks SQLite holds on it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_entry_only_names_its_file() {
        use std::os::fd::AsRawFd;
        let file = tempfile::NamedTempFile::new().unwrap();
        let entry = Entry::open(file.path()).unwrap();
        // SAFETY: the entry's descriptor is open.
        let flags = unsafe { libc::fcntl(entry.0.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags & 0x20_0000, 0, "O_PATH is not set: {flags:#o}");
    }

    #[test]
    fn database_is_0600_and_existing_one_is_tightened_with_wal_and_shm() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            assert_eq!(prepare_private_database(&db).unwrap(), None);
            assert_eq!(mode(&db), 0o600);
            for suffix in ["", "-wal", "-shm"] {
                let file = sibling(&db, suffix);
                std::fs::write(&file, b"x").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            assert_eq!(prepare_private_database(&db).unwrap(), None);
            for suffix in ["", "-wal", "-shm"] {
                assert_eq!(mode(&sibling(&db, suffix)), 0o600, "{suffix}");
            }
            assert_eq!(std::fs::read(&db).unwrap(), b"x", "content is kept");
        });
    }

    #[test]
    fn prepare_opens_when_chmod_is_refused_and_still_creates_new_files_0600() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let refused = |_: &Entry, _: u32| Err(io::Error::from_raw_os_error(libc::EPERM));
            let existing = root.path().join("old.db");
            std::fs::write(&existing, b"x").unwrap();
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o664)).unwrap();
            let warning =
                prepare_with(&existing, Access::Create, current_user(), &refused).unwrap();
            assert!(warning.is_some_and(|w| w.message.contains("could not restrict")));
            let fresh = root.path().join("new.db");
            assert_eq!(
                prepare_with(&fresh, Access::Create, current_user(), &refused).unwrap(),
                None
            );
            assert_eq!(mode(&fresh), 0o600, "created owner-only, no chmod needed");
        });
    }

    #[test]
    fn a_mode_that_cannot_be_changed_is_a_warning_not_an_error() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            std::fs::write(&db, b"x").unwrap();
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o664)).unwrap();
            // What a FAT volume or a file of another user answers to chmod.
            let refused = |_: &Entry, _: u32| Err(io::Error::from_raw_os_error(libc::EPERM));
            let warning = tighten(&db, current_user(), &refused).expect("a warning");
            assert!(warning.contains("could not restrict"), "{warning}");
            assert!(warning.contains("664"), "{warning}");
            assert_eq!(mode(&db), 0o664, "unchanged");
            // A file with nothing to tighten, or a missing one, says nothing.
            assert_eq!(
                tighten(&root.path().join("none"), current_user(), &refused),
                None
            );
            std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(tighten(&db, current_user(), &refused), None);
        });
    }

    #[test]
    fn a_dangling_link_is_an_error_and_nothing_is_created_through_it() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("missing.db");
            let link = root.path().join("x.db");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let error = prepare_private_database(&link).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
            assert!(
                error
                    .to_string()
                    .contains("symbolic link to a missing file"),
                "{error}"
            );
            assert!(!target.exists());
        });
    }

    #[test]
    fn a_link_to_a_file_is_not_followed_and_its_target_keeps_its_mode() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("real.db");
            std::fs::write(&target, b"x").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
            let link = root.path().join("x.db");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let warning = prepare_private_database(&link).unwrap().expect("a warning");
            assert_eq!(warning.code, "store_not_private");
            assert!(
                warning.message.contains("not a regular file"),
                "{warning:?}"
            );
            assert_eq!(mode(&target), 0o644);
        });
    }

    /// Something else puts a link at the path between the check of the file and the change of its mode.
    #[test]
    fn a_link_put_in_place_of_the_file_during_the_check_is_not_followed() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            let other = root.path().join("other");
            for file in [&db, &other] {
                std::fs::write(file, b"x").unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            let swapped = |entry: &Entry, new_mode: u32| {
                std::fs::rename(&db, root.path().join("moved")).unwrap();
                std::os::unix::fs::symlink(&other, &db).unwrap();
                entry.chmod(new_mode)
            };
            tighten(&db, current_user(), &swapped);
            assert_eq!(mode(&other), 0o644, "the target of the link is unchanged");
        });
    }

    #[test]
    fn a_file_of_another_user_is_reported_and_keeps_its_mode() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            for shared in [0o600, 0o644] {
                std::fs::write(&db, b"x").unwrap();
                std::fs::set_permissions(&db, std::fs::Permissions::from_mode(shared)).unwrap();
                let warning = prepare_with(
                    &db,
                    Access::Create,
                    current_user().wrapping_add(1),
                    &Entry::chmod,
                )
                .unwrap()
                .expect("a warning");
                assert!(
                    warning.message.contains("belongs to another user"),
                    "{warning:?}"
                );
                assert_eq!(mode(&db), shared);
            }
        });
    }

    #[test]
    fn a_uri_that_only_reads_changes_no_mode_and_one_that_writes_tightens() {
        with_umask_022(|| {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("x.db");
            std::fs::write(&db, b"x").unwrap();
            for (query, expected) in [
                ("mode=ro", 0o644),
                ("immutable=1", 0o644),
                ("mode=rwc&immutable=yes", 0o644),
                ("mode=rw&immutable=0", 0o600),
            ] {
                std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
                let uri = PathBuf::from(file_uri(&db, query));
                assert_eq!(prepare_private_database(&uri).unwrap(), None, "{query}");
                assert_eq!(mode(&db), expected, "{query}");
            }
        });
    }

    #[test]
    fn escaped_bytes_that_are_not_utf8_name_the_file_with_those_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let file = database_file(Path::new("file:/data/caf%E9.db"))
            .unwrap()
            .unwrap();
        assert_eq!(file.as_os_str().as_bytes(), b"/data/caf\xE9.db");
    }
}

#[test]
fn a_folder_as_the_database_path_is_an_error_and_keeps_its_mode() {
    #[cfg(unix)]
    let _umask = super::test_support::Umask022::set();
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("project");
    std::fs::create_dir(&folder).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o775)).unwrap();
    }
    for path in [folder.clone(), PathBuf::from(file_uri(&folder, "mode=rwc"))] {
        let error = prepare_private_database(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::IsADirectory, "{error}");
        assert!(error.to_string().contains("is a folder"), "{error}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o775, "the folder keeps its mode");
    }
    assert!(folder.is_dir());
}

#[test]
fn a_file_uri_is_prepared_as_the_file_it_names() {
    #[cfg(unix)]
    let _umask = super::test_support::Umask022::set();
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("x.db");
    let uri = PathBuf::from(file_uri(&db, "mode=rwc"));
    assert_eq!(database_file(&uri).unwrap(), Some(db.clone()));
    for memory in [":memory:", "", "file::memory:", "file:x.db?mode=memory"] {
        assert_eq!(database_file(Path::new(memory)).unwrap(), None, "{memory}");
    }
    assert_eq!(prepare_private_database(&uri).unwrap(), None);
    // On Unix the file is created here, private before SQLite opens it; elsewhere SQLite creates it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let opened = rusqlite::Connection::open(&uri).unwrap();
    assert!(db.is_file(), "SQLite opens the file the URI names");
    drop(opened);
}

/// A drive path in a URI, with its colon and backslashes escaped or not, is the file SQLite opens.
#[cfg(windows)]
#[test]
fn a_drive_path_in_a_uri_is_the_file_sqlite_opens() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().to_string_lossy().into_owned();
    let slashed = folder.replace('\\', "/");
    for (name, uri) in [
        ("slashes.db", format!("file:///{slashed}/slashes.db")),
        (
            "colon.db",
            format!("file:///{}/colon.db", slashed.replace(':', "%3A")),
        ),
        (
            "escaped.db",
            format!("file:///{}%5Cescaped.db", folder.replace('\\', "%5C")),
        ),
        ("raw.db", format!("file:{folder}\\raw.db")),
    ] {
        let named = database_file(Path::new(&uri)).unwrap().unwrap();
        drop(rusqlite::Connection::open(&uri).unwrap());
        let db = root.path().join(name);
        assert!(db.is_file(), "SQLite: {uri}");
        assert_eq!(
            crate::paths::canonicalize(&named).unwrap(),
            crate::paths::canonicalize(&db).unwrap(),
            "{uri}"
        );
    }
}

#[test]
fn a_uri_that_forbids_creating_its_missing_file_is_an_error_and_creates_nothing() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("folder").join("mistyped.db");
    for query in [
        "mode=rw",
        "mode=ro",
        "immutable=1",
        "mode=rwc&mode=rw",
        "mode=rwc&immutable=true",
    ] {
        let uri = PathBuf::from(file_uri(&db, query));
        create_database_parent(&uri).unwrap();
        let error = prepare_private_database(&uri).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{query}: {error}");
        assert!(
            error.to_string().contains("does not allow creating it"),
            "{query}: {error}"
        );
        assert!(!db.parent().unwrap().exists(), "{query}");
    }
    let error = prepare_private_database(Path::new(&file_uri(&db, "mode=wr"))).unwrap_err();
    assert_eq!(error.to_string(), "no such access mode: wr");
}

/// Whether SQLite opens a URI, in memory or creating the file, for repeated and odd parameters.
#[test]
fn a_uri_is_read_as_sqlite_reads_it() {
    use rusqlite::Connection;
    #[derive(Debug, PartialEq)]
    enum Opened {
        Memory,
        CreatesTheFile,
        NothingCreated,
    }
    use Opened::*;
    for (query, expected) in [
        ("mode=memory&mode=rwc", CreatesTheFile),
        ("mode=rwc&mode=memory", Memory),
        ("vfs=memdb&mode=rwc", Memory),
        ("mode=memory&mode=ro", NothingCreated),
        ("mode=ro&mode=rwc", NothingCreated),
        ("mode=rwc&mode=rw", NothingCreated),
        ("mode=RWC", NothingCreated),
        ("%6Dode=memory", Memory),
        ("mode=memory%00x", Memory),
        ("x=1&&mode=memory#&mode=rwc", Memory),
        ("mode=rwc%", NothingCreated),
    ] {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("x.db");
        let uri = file_uri(&db, query);
        let opened = Connection::open(&uri);
        let sqlite = match &opened {
            Ok(conn) if conn.path().is_none_or(str::is_empty) => Memory,
            _ if db.exists() => CreatesTheFile,
            _ => NothingCreated,
        };
        drop(opened);
        assert_eq!(sqlite, expected, "SQLite: {query}");
        let read = match database_target(Path::new(&uri)) {
            Ok(None) => Memory,
            Ok(Some((file, Access::Create))) => {
                assert_eq!(file, db, "{query}");
                CreatesTheFile
            }
            Ok(Some(_)) | Err(_) => NothingCreated,
        };
        assert_eq!(read, expected, "{query}");
    }
}

#[test]
fn a_leading_tilde_is_the_home_folder_and_an_error_without_one() {
    let home = Some(PathBuf::from("home"));
    assert_eq!(
        expand_home(Path::new("~/box/m.db"), home.clone()).unwrap(),
        Path::new("home").join("box/m.db")
    );
    assert_eq!(
        expand_home(Path::new("x/~"), home).unwrap(),
        Path::new("x/~")
    );
    assert!(expand_home(Path::new("~/m.db"), Some("".into())).is_err());
    let error = expand_home(Path::new("~/m.db"), None).unwrap_err();
    assert!(error.contains("home directory unavailable"), "{error}");
}

use super::*;

type Linker = fn(&Path, &Path) -> io::Result<()>;
const LINK: Linker = |from, to| fs::hard_link(from, to);
const NO_LINKS: Linker = |_, _| Err(io::Error::from(io::ErrorKind::Unsupported));

/// The folders for `b`, a copy of `id`, with nothing in them.
fn begun(base: &Path, results: Option<&Path>, id: &str, link: Linker) -> io::Result<ForkedOutputs> {
    ForkedOutputs::in_base(base, [None, results], id, "b", None, Box::new(link))
}

/// What `text` names.
fn named(forked: &ForkedOutputs, text: &str) -> Named {
    let mut named = Named::default();
    forked.look(text, &mut named);
    named
}

/// A text that names every file of session `id` that is there.
fn all_of(base: &Path, id: &str) -> String {
    let folders = [id, &session_output_id(id)].map(session_folder_name);
    let folders = folders.iter().map(|name| base.join(name));
    let names = folders.filter(|f| f.exists()).flat_map(|folder| {
        let names = files(&folder).into_iter();
        names.map(move |(name, _)| folder.join(name).to_string_lossy().into_owned())
    });
    names.collect::<Vec<_>>().join(" ")
}

/// A copy of `a` with all its files.
fn copied(base: &Path, link: Linker) -> ForkedOutputs {
    let mut forked = begun(base, None, "a", link).unwrap();
    let named = named(&forked, &all_of(base, "a"));
    forked.take(&named).unwrap();
    forked
}

/// A base with the folders of session `a`: an output, a rotated log and an MCP result.
fn source() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let base = tempfile::tempdir().unwrap();
    let folder = base.path().join("session-a");
    let mcp = base
        .path()
        .join(session_folder_name(&session_output_id("a")));
    fs::create_dir_all(folder.join("jobs")).unwrap();
    fs::create_dir(&mcp).unwrap();
    for (name, text) in [
        ("bash-1.out", "output"),
        (".ish-in-use", ""),
        (".ish-masked", "s 6 bash-1.out\n"),
        ("jobs/bash-1.log", "new"),
        ("jobs/bash-1.log.1", "old"),
        ("jobs/bash-1.log.pos", "3\n"),
    ] {
        fs::write(folder.join(name), text).unwrap();
    }
    fs::write(mcp.join("mcp-x.out"), "result").unwrap();
    (base, folder, mcp)
}

/// Every file under `folder` with its text, sorted.
fn files(folder: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(next).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
                continue;
            }
            let path = entry.path();
            let name = path.strip_prefix(folder).unwrap().to_string_lossy();
            found.push((name.replace('\\', "/"), fs::read_to_string(&path).unwrap()));
        }
    }
    found.sort();
    found
}

#[test]
fn a_copy_has_the_files_and_neither_locks_nor_notes() {
    for link in [LINK, NO_LINKS] {
        let (base, folder, mcp) = source();
        let forked = copied(base.path(), link);
        assert!(!forked.is_empty());
        forked.keep();
        fs::remove_dir_all(&folder).unwrap();
        fs::remove_dir_all(&mcp).unwrap();
        let expected = [
            // The logs had no mark: the copy was looked at when it was stored.
            (
                ".ish-masked",
                "s 6 bash-1.out\nf 6 bash-1.out\nf 3 jobs/bash-1.log.1\nf 3 jobs/bash-1.log\n",
            ),
            ("bash-1.out", "output"),
            ("jobs/bash-1.log", "new"),
            ("jobs/bash-1.log.1", "old"),
            ("jobs/bash-1.log.pos", "3\n"),
        ]
        .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(files(&base.path().join("session-b")), expected);
        let mcp = base
            .path()
            .join(session_folder_name(&session_output_id("b")));
        let expected = [(".ish-masked", "f 6 mcp-x.out\n"), ("mcp-x.out", "result")]
            .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(files(&mcp), expected);
    }
}

/// The MCP results of a session in a store on disk are beside that store.
#[test]
fn a_copy_has_the_results_kept_beside_the_store() {
    let root = tempfile::tempdir().unwrap();
    let kept = root.path().join("sessions.db.mcp");
    fs::create_dir_all(kept.join("a")).unwrap();
    fs::write(kept.join("a/mcp-x.out"), "result").unwrap();
    let mut forked = begun(root.path(), Some(&kept), "a", LINK).unwrap();
    // a bare id is the session's folder only in the folder of the results
    for (text, renamed) in [
        (
            "/t/sessions.db.mcp/a/mcp-x.out",
            "/t/sessions.db.mcp/b/mcp-x.out",
        ),
        (
            r"C:\\sessions.db.mcp\\a\\mcp-x.out",
            r"C:\\sessions.db.mcp\\b\\mcp-x.out",
        ),
        (
            "/work/a/mcp-x.out /a /mysessions.db.mcp/a/x",
            "/work/a/mcp-x.out /a /mysessions.db.mcp/a/x",
        ),
        (
            "/sessions.db.mcp/x/a/y /sessions.db.mcp/ab",
            "/sessions.db.mcp/x/a/y /sessions.db.mcp/ab",
        ),
    ] {
        assert_eq!(forked.rename(text), renamed);
    }
    let named = named(&forked, "/t/sessions.db.mcp/a/mcp-x.out");
    forked.take(&named).unwrap();
    forked.keep();
    fs::remove_dir_all(kept.join("a")).unwrap();
    assert_eq!(
        fs::read_to_string(kept.join("b/mcp-x.out")).unwrap(),
        "result"
    );
}

#[test]
fn a_session_without_output_folders_gives_its_copy_none() {
    let base = tempfile::tempdir().unwrap();
    let mut forked = begun(base.path(), None, "a", LINK).unwrap();
    let named = named(&forked, "/session-a/bash-1.out");
    forked.take(&named).unwrap();
    assert!(forked.is_empty());
    assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
}

#[test]
fn a_copy_that_is_not_kept_or_fails_leaves_no_folder() {
    let (base, folder, mcp) = source();
    let forked = copied(base.path(), LINK);
    assert_eq!(fs::read_dir(base.path()).unwrap().count(), 4);
    drop(forked);
    assert_eq!(fs::read_dir(base.path()).unwrap().count(), 2);
    assert_eq!(files(&folder).len(), 6);
    // a folder that is there already stays as it is
    let taken = base
        .path()
        .join(session_folder_name(&session_output_id("b")));
    fs::create_dir(&taken).unwrap();
    let error = begun(base.path(), None, "a", LINK).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(!base.path().join("session-b").exists());
    assert!(taken.exists());
    assert_eq!(files(&mcp).len(), 1);
}

#[test]
fn only_whole_folder_names_in_paths_are_renamed() {
    let base = tempfile::tempdir().unwrap();
    let forked = begun(base.path(), None, "a", LINK).unwrap();
    for (text, renamed) in [
        ("see /t/session-a/x.out", "see /t/session-b/x.out"),
        (r"C:\\t\\session-a\\x.out", r"C:\\t\\session-b\\x.out"),
        ("/session-a", "/session-b"),
        ("/session-a1/x /session-a/y", "/session-a1/x /session-b/y"),
        (
            "session-a and my-session-a/x",
            "session-a and my-session-a/x",
        ),
    ] {
        assert_eq!(forked.rename(text), renamed);
    }
}

/// A file that no copied text names belongs to a turn the copy does not have.
#[test]
fn only_what_is_named_goes_along() {
    let (base, folder, _) = source();
    fs::write(folder.join("bash-1.output"), "longer name").unwrap();
    fs::write(folder.join("bash-2.out"), "of the next turn").unwrap();
    let mut forked = begun(base.path(), None, "a", LINK).unwrap();
    let text = r#"{"text":"in /t/session-a/bash-1.out\nand /t/session-a/jobs/bash-1.log."}"#;
    let named = named(&forked, text);
    forked.take(&named).unwrap();
    forked.keep();
    let names: Vec<_> = files(&base.path().join("session-b"))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let log = "jobs/bash-1.log";
    let rotated = [format!("{log}.1"), format!("{log}.pos")];
    assert_eq!(
        names,
        [".ish-masked", "bash-1.out", log, &rotated[0], &rotated[1]]
    );
}

/// The second time only the difference is brought: new files, a log rotated or grown meanwhile,
/// and a file no longer named goes.
#[test]
fn files_are_brought_up_to_date() {
    for link in [LINK, NO_LINKS] {
        let (base, folder, _) = source();
        let mut forked = copied(base.path(), link);
        fs::write(folder.join("bash-2.out"), "second").unwrap();
        fs::rename(
            folder.join("jobs/bash-1.log"),
            folder.join("jobs/bash-1.log.1"),
        )
        .unwrap();
        fs::write(folder.join("jobs/bash-1.log"), "newest").unwrap();
        fs::write(folder.join("jobs/bash-1.log.pos"), "6\n").unwrap();
        let text = "/session-a/bash-2.out /session-a/jobs/bash-1.log";
        let named = named(&forked, text);
        forked.take(&named).unwrap();
        forked.keep();
        let mut found = files(&base.path().join("session-b"));
        found.retain(|(name, _)| name != ".ish-masked");
        let expected = [
            ("bash-2.out", "second"),
            ("jobs/bash-1.log", "newest"),
            ("jobs/bash-1.log.1", "new"),
            ("jobs/bash-1.log.pos", "6\n"),
        ]
        .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(found, expected);
    }
}

/// A log outside the session's folder gets a place in the copy's, with what belongs to it; one
/// inside is only renamed.
#[test]
fn a_log_kept_elsewhere_gets_a_place_in_the_copy() {
    for link in [LINK, NO_LINKS] {
        let (base, folder, _) = source();
        let logs = tempfile::tempdir().unwrap();
        let log = logs.path().join("bash-1.log");
        for (name, text) in [
            ("bash-1.log", "tail"),
            ("bash-1.log.1", "head"),
            ("bash-1.log.pos", "9\n"),
            (
                ".ish-masked",
                "f 4 bash-1.log\nf 4 bash-1.log.1\nf 1 other.log\n",
            ),
            ("other.log", "x"),
        ] {
            fs::write(logs.path().join(name), text).unwrap();
        }
        let mut forked = begun(base.path(), None, "a", link).unwrap();
        let copy = base.path().join("session-b");
        let inside = folder.join("jobs/bash-1.log");
        let kept = forked.take_log(&inside.to_string_lossy());
        assert_eq!(PathBuf::from(kept), copy.join("jobs/bash-1.log"));
        let log = log.to_string_lossy().into_owned();
        let moved = forked.take_log(&log);
        assert_eq!(PathBuf::from(&moved), copy.join("jobs/1-bash-1.log"));
        assert_eq!(forked.take_log(&log), moved);
        assert_eq!(
            forked.rename(&format!("in {log}, {log}x")),
            format!("in {moved}, {log}x")
        );
        forked.take(&Named::default()).unwrap();
        forked.keep();
        fs::remove_dir_all(logs.path()).unwrap();
        let expected = [
            (
                ".ish-masked",
                "f 4 jobs/1-bash-1.log\nf 4 jobs/1-bash-1.log.1\n",
            ),
            ("jobs/1-bash-1.log", "tail"),
            ("jobs/1-bash-1.log.1", "head"),
            ("jobs/1-bash-1.log.pos", "9\n"),
        ]
        .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(files(&copy), expected);
    }
}

// ----- a copy cut short by a crash -----

/// The process that copied dies: nobody holds the notes. The lock belongs to the open file, which a child that another
/// test starts at this moment shares until it runs its program, so closing the file alone would not give it back.
fn dies(mut copying: ForkedOutputs) {
    for folder in &mut copying.folders {
        if let Some(held) = folder.held.take() {
            held.unlock().unwrap();
        }
    }
}

/// What a process that died during a copy left: the folders with their notes, held by nobody.
fn crashed(base: &Path, results: Option<&Path>, id: &str, new_id: &str, store: Option<&Path>) {
    let mut forked =
        ForkedOutputs::in_base(base, [None, results], id, new_id, store, Box::new(LINK)).unwrap();
    let named = named(&forked, &all_of(base, id));
    forked.take(&named).unwrap();
    dies(forked);
}

#[test]
fn what_a_crash_left_of_a_copy_goes_and_nothing_else() {
    let (base, _, _) = source();
    let stores = tempfile::tempdir().unwrap();
    let [mine, other] = ["mine.db", "other.db"].map(|name| {
        fs::write(stores.path().join(name), "").unwrap();
        stores.path().join(name)
    });
    crashed(base.path(), None, "a", "lost", Some(&mine));
    crashed(base.path(), None, "a", "stored", Some(&mine));
    crashed(base.path(), None, "a", "others", Some(&other));
    crashed(base.path(), None, "a", "memory", None);
    crashed(base.path(), None, "a", "unknown", Some(&mine));
    let new = |link: Linker| {
        ForkedOutputs::in_base(
            base.path(),
            [None, None],
            "a",
            "b",
            Some(&mine),
            Box::new(link),
        )
        .unwrap()
    };
    let mut running = new(LINK);
    let all = named(&running, &all_of(base.path(), "a"));
    running.take(&all).unwrap();

    let stored = |id: &str| match id {
        "stored" => Some(true),
        "unknown" => None,
        _ => Some(false),
    };
    sweep_in(&[base.path()], &mine, stored);
    let folder = |id: &str| base.path().join(session_folder_name(id));
    for id in ["lost", "mcp/lost"] {
        assert!(!folder(id).exists(), "{id}");
    }
    for id in ["stored", "others", "memory", "unknown", "b"] {
        assert!(folder(id).join("bash-1.out").exists(), "{id}");
        assert_eq!(folder(id).join(NOTE).exists(), id != "stored", "{id}");
        assert!(folder(&session_output_id(id)).join("mcp-x.out").exists());
    }
    // a session without a note is never touched, whatever the store says of it
    assert_eq!(files(&folder("a")).len(), 6);
    // the copying that ran is finished as if nobody had looked
    running.keep();
    assert!(folder("b").join("bash-1.out").exists());
    assert!(!folder("b").join(NOTE).exists());
}

#[test]
fn the_results_beside_the_store_are_looked_at_too() {
    let base = tempfile::tempdir().unwrap();
    let store = base.path().join("s.db");
    fs::write(&store, "").unwrap();
    let results = base.path().join("s.db.mcp");
    fs::create_dir_all(results.join("a")).unwrap();
    fs::write(results.join("a/mcp-x.out"), "result").unwrap();
    let mut forked = ForkedOutputs::in_base(
        base.path(),
        [None, Some(&results)],
        "a",
        "b",
        Some(&store),
        Box::new(LINK),
    )
    .unwrap();
    let named = named(&forked, "/s.db.mcp/a/mcp-x.out");
    forked.take(&named).unwrap();
    dies(forked);
    assert!(results.join("b/mcp-x.out").exists());
    sweep_in(&[&results], &store, |_| Some(false));
    assert!(!results.join("b").exists());
    assert!(results.join("a/mcp-x.out").exists());
}

/// A masking writes its marks in any folder it looks at, by the folder's name, also while a sweep removes
/// that folder: the folder goes all the same.
#[test]
fn a_swept_folder_goes_while_marks_are_written_in_it() {
    let base = tempfile::tempdir().unwrap();
    let store = base.path().join("s.db");
    fs::write(&store, "").unwrap();
    let file = ish_data_plane::paths::canonicalize(&store).unwrap();
    let results = base.path().join("s.db.mcp");
    for round in 0..200 {
        let folder = results.join(round.to_string());
        fs::create_dir_all(&folder).unwrap();
        for n in 0..20 {
            fs::write(folder.join(format!("bash-{n}.out")), "x").unwrap();
        }
        fs::write(folder.join(NOTE), format!("{round}\n{}", file.display())).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = crate::private::append_file(&folder.join(MARKS));
                }
            });
            sweep_in(&[&results], &store, |_| Some(false));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(fs::read_dir(&results).unwrap().count(), 0, "round {round}");
    }
}

/// A copy made of a session whose own note is still there does not take that note for its own.
#[test]
fn the_note_of_the_source_stays_with_it() {
    let (base, folder, _) = source();
    fs::write(folder.join(NOTE), "a\n/s.db").unwrap();
    copied(base.path(), LINK).keep();
    assert!(!base.path().join("session-b").join(NOTE).exists());
    assert!(folder.join(NOTE).exists());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    #[test]
    fn what_changes_in_place_is_copied_and_the_outputs_are_shared() {
        let (base, folder, _) = source();
        copied(base.path(), LINK).keep();
        let copy = base.path().join("session-b");
        let shared = |name: &str| {
            let inode = |folder: &Path| fs::metadata(folder.join(name)).unwrap().ino();
            inode(&folder) == inode(&copy)
        };
        assert!(shared("bash-1.out"));
        assert!(shared("jobs/bash-1.log"));
        assert!(!shared(".ish-masked"));
        assert!(!shared("jobs/bash-1.log.pos"));
        for made in [copy.clone(), copy.join("jobs")] {
            let mode = fs::metadata(made).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn links_are_neither_followed_nor_taken_along() {
        for link in [LINK, NO_LINKS] {
            let (base, folder, _) = source();
            let elsewhere = tempfile::tempdir().unwrap();
            fs::write(elsewhere.path().join("private"), "private").unwrap();
            let there = all_of(base.path(), "a");
            symlink(elsewhere.path(), folder.join("folder")).unwrap();
            symlink(elsewhere.path().join("private"), folder.join("bash-2.out")).unwrap();
            let mut forked = begun(base.path(), None, "a", link).unwrap();
            let text = there + " /session-a/folder/private /session-a/bash-2.out";
            let named = named(&forked, &text);
            forked.take(&named).unwrap();
            forked.keep();
            let copy = base.path().join("session-b");
            assert_eq!(files(&copy).len(), 5);
            assert!(fs::symlink_metadata(copy.join("folder")).is_err());
            assert!(fs::symlink_metadata(copy.join("bash-2.out")).is_err());
        }
        // and a link in place of the folder is refused
        let (base, _, _) = source();
        symlink(base.path().join("session-a"), base.path().join("session-l")).unwrap();
        assert!(begun(base.path(), None, "l", LINK).is_err());
        assert!(!base.path().join("session-b").exists());
    }

    /// A process died while it masked: its note goes with the source, so what it says is done
    /// before the files are shared.
    #[test]
    fn a_masking_cut_short_is_finished_before_the_files_are_shared() {
        let (base, folder, _) = source();
        fs::write(folder.join("bash-2.out"), "a **cret b").unwrap();
        fs::write(folder.join(".bash-2.mask"), "out 2 8\nend\n").unwrap();
        copied(base.path(), LINK).keep();
        let copy = base.path().join("session-b");
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(
            fs::read_to_string(copy.join("bash-2.out")).unwrap(),
            "a ****** b"
        );
        assert!(!copy.join(".bash-2.mask").exists());
    }

    #[test]
    fn a_sweep_follows_no_link() {
        let (base, _, _) = source();
        let elsewhere = tempfile::tempdir().unwrap();
        let store = elsewhere.path().join("s.db");
        fs::write(&store, "").unwrap();
        crashed(base.path(), None, "a", "lost", Some(&store));
        let lost = base.path().join("session-lost");
        // the folder behind a link, a note that is a link, and a link in a folder that goes
        let moved = elsewhere.path().join("moved");
        fs::create_dir(&moved).unwrap();
        fs::copy(lost.join(NOTE), moved.join(NOTE)).unwrap();
        symlink(&moved, base.path().join("session-link")).unwrap();
        let noted = base.path().join("session-noted");
        fs::create_dir(&noted).unwrap();
        symlink(moved.join(NOTE), noted.join(NOTE)).unwrap();
        symlink(&moved, lost.join("inside")).unwrap();
        sweep_in(&[base.path()], &store, |_| Some(false));
        assert!(!lost.exists());
        assert!(noted.exists());
        assert!(moved.join(NOTE).exists());
    }
}

use super::*;

const LINK: Link<'static> = &|from, to| fs::hard_link(from, to);
const NO_LINKS: Link<'static> = &|_, _| Err(io::Error::from(io::ErrorKind::Unsupported));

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
    fs::write(mcp.join(SESSION_MARKER), "").unwrap();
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
        let forked = ForkedOutputs::in_base(base.path(), "a", "b", link).unwrap();
        assert!(!forked.is_empty());
        forked.keep();
        fs::remove_dir_all(&folder).unwrap();
        fs::remove_dir_all(&mcp).unwrap();
        let expected = [
            (".ish-masked", "s 6 bash-1.out\n"),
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
        let expected = [(SESSION_MARKER, ""), ("mcp-x.out", "result")]
            .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(files(&mcp), expected);
    }
}

#[test]
fn a_session_without_output_folders_gives_its_copy_none() {
    let base = tempfile::tempdir().unwrap();
    let forked = ForkedOutputs::in_base(base.path(), "a", "b", LINK).unwrap();
    assert!(forked.is_empty());
    assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
}

#[test]
fn a_copy_that_is_not_kept_or_fails_leaves_no_folder() {
    let (base, folder, mcp) = source();
    drop(ForkedOutputs::in_base(base.path(), "a", "b", LINK).unwrap());
    assert_eq!(fs::read_dir(base.path()).unwrap().count(), 2);
    assert_eq!(files(&folder).len(), 6);
    // the second folder is there already: the first goes again, that one stays as it is
    let taken = base
        .path()
        .join(session_folder_name(&session_output_id("b")));
    fs::create_dir(&taken).unwrap();
    let error = ForkedOutputs::in_base(base.path(), "a", "b", LINK).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(!base.path().join("session-b").exists());
    assert!(taken.exists());
    assert_eq!(files(&mcp).len(), 2);
}

#[test]
fn only_whole_folder_names_in_paths_are_renamed() {
    let forked = ForkedOutputs {
        made: Vec::new(),
        names: vec![("session-a".into(), "session-b".into())],
    };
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

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    #[test]
    fn what_changes_in_place_is_copied_and_the_outputs_are_shared() {
        let (base, folder, _) = source();
        ForkedOutputs::in_base(base.path(), "a", "b", LINK)
            .unwrap()
            .keep();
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
            symlink(elsewhere.path(), folder.join("folder")).unwrap();
            symlink(elsewhere.path().join("private"), folder.join("bash-2.out")).unwrap();
            ForkedOutputs::in_base(base.path(), "a", "b", link)
                .unwrap()
                .keep();
            let copy = base.path().join("session-b");
            assert_eq!(files(&copy).len(), 5);
            assert!(fs::symlink_metadata(copy.join("folder")).is_err());
            assert!(fs::symlink_metadata(copy.join("bash-2.out")).is_err());
        }
        // and a link in place of the folder is refused
        let (base, _, _) = source();
        symlink(base.path().join("session-a"), base.path().join("session-l")).unwrap();
        assert!(ForkedOutputs::in_base(base.path(), "l", "b", LINK).is_err());
        assert!(!base.path().join("session-b").exists());
    }

    /// A process died while it masked: its note goes with the source, so what it says is done
    /// before the files are shared.
    #[test]
    fn a_masking_cut_short_is_finished_before_the_files_are_shared() {
        let (base, folder, _) = source();
        fs::write(folder.join("bash-2.out"), "a **cret b").unwrap();
        fs::write(folder.join(".bash-2.mask"), "out 2 8\nend\n").unwrap();
        ForkedOutputs::in_base(base.path(), "a", "b", LINK)
            .unwrap()
            .keep();
        let copy = base.path().join("session-b");
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(
            fs::read_to_string(copy.join("bash-2.out")).unwrap(),
            "a ****** b"
        );
        assert!(!copy.join(".bash-2.mask").exists());
    }
}

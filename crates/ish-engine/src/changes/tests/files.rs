//! The list of the files a session changed, and their diffs.

use super::*;

/// The one file listed at `path`.
fn file(changes: &SessionChanges, path: &str) -> ChangedFile {
    let found: Vec<_> = changes.files.iter().filter(|f| f.path == path).collect();
    assert_eq!(found.len(), 1, "{path}: {:#?}", changes.files);
    found[0].clone()
}

fn listed(changes: &SessionChanges) -> Vec<(&str, FileStatus)> {
    changes
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.status))
        .collect()
}

/// Runs `git apply` with `patch` in `dir`; what it said when it refused.
fn apply(dir: &Path, patch: &str, args: &[&str]) -> Result<(), String> {
    let at = dir.join("../patch");
    std::fs::write(&at, patch).unwrap();
    let output = Command::new("git")
        .current_dir(dir)
        .arg("-c")
        .arg("core.autocrlf=false")
        .arg("apply")
        .arg("--whitespace=nowarn")
        .args(args)
        .arg(&at)
        .output()
        .unwrap();
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// The files outside git's own folder.
fn work(space: &Space) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut all = everything(&space.root);
    all.retain(|path, _| !path.starts_with(space.root.join(".git")));
    all
}

#[test]
fn a_combined_diff_takes_the_workspace_back_and_forth() {
    let space = repo();
    let numbers = |changed: &str| {
        (0..60)
            .map(|n| match n {
                5 | 40 => format!("{changed}\n"),
                n => format!("{n}\n"),
            })
            .collect::<String>()
    };
    space.write("long.txt", numbers("old"));
    space.write("moved.txt", numbers("moved"));
    space.write("edited.txt", numbers("x").replace("7\n", "seven\n"));
    space.write("no newline", "one\ntwo");
    space.write("returns.txt", "a\rb\r\nc\n");
    space.write("empty.txt", "");
    // names Windows does not take
    let (tab, quote) = if cfg!(windows) {
        ("tab here", "quoted.txt")
    } else {
        ("tab\there", "quo\\te\"d.txt")
    };
    space.write(tab, "tab\n");
    space.write("ünï.txt", "text\n");
    let before = work(&space);
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "long.txt", &numbers("new"));
    tracker.command(|| {
        let at = |name: &str| space.root.join(name);
        std::fs::rename(at("moved.txt"), at("sub/moved to.txt")).unwrap();
        std::fs::remove_file(at("edited.txt")).unwrap();
        space.write("edited then.txt", numbers("y").replace("7\n", "seven\n"));
        std::fs::remove_file(at("sub/b.txt")).unwrap();
        std::fs::remove_file(at("empty.txt")).unwrap();
        space.write("also empty.txt", "");
        space.write("no newline", "one\nthree");
        space.write("a.txt", "a");
        space.write("returns.txt", "a\rB\r\nc\n");
        space.write(quote, "new\n");
        space.write(tab, "tabs\n");
        space.write("ünï.txt", "Text\n");
        space.write("dir/new.txt", "one\ntwo\n");
    });
    let after = work(&space);
    let changes = tracker.changes(None).unwrap();
    let patch = changes.combined_diff();
    assert!(
        changes.files.iter().all(|f| f.omitted.is_none()),
        "{changes:#?}"
    );
    assert!(
        patch
            .contains("similarity index 100%\nrename from moved.txt\nrename to sub/moved to.txt\n"),
        "{patch}"
    );
    assert_eq!(
        file(&changes, "edited then.txt").old_path.unwrap(),
        "edited.txt"
    );
    assert_eq!(patch.matches("\\ No newline at end of file").count(), 3);
    // two changes far apart are two hunks
    assert_eq!(
        file(&changes, "long.txt")
            .diff
            .unwrap()
            .matches("\n@@ ")
            .count(),
        2
    );

    apply(&space.root, &patch, &["-R"]).unwrap();
    assert_eq!(work(&space), before);
    apply(&space.root, &patch, &[]).unwrap();
    assert_eq!(work(&space), after);
}

#[test]
fn a_diff_is_what_git_prints() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "a\nb\n");
    tracker.tool(&space, "new.txt", "n\n");
    let changes = tracker.changes(None).unwrap();
    assert_eq!(
        changes.combined_diff(),
        "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1,2 @@\n a\n+b\n\
         diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+n\n"
    );
    let a = file(&changes, "a.txt");
    assert_eq!((a.added, a.removed), (Some(1), Some(0)));
}

#[test]
fn each_file_is_compared_from_its_first_change_to_its_last() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "one\n");
    tracker.tool(&space, "sub/b.txt", "passing\n");
    tracker.tool(&space, "gone.txt", "gone\n");
    let second = tracker.turn();
    tracker.tool(&space, "a.txt", "two\n");
    tracker.tool(&space, "sub/b.txt", "b\n");
    tracker.tool_with(&space, "gone.txt", || {
        std::fs::remove_file(space.root.join("gone.txt")).unwrap();
    });
    let changes = tracker.changes(None).unwrap();
    // what ends as it began is not listed
    assert_eq!(listed(&changes), [("a.txt", FileStatus::Modified)]);
    let a = file(&changes, "a.txt");
    assert!(a.diff.unwrap().ends_with("-a\n+two\n"));
    assert_eq!(a.checkpoints, [1, 2]);
    assert_eq!(a.certainty, Certainty::Certain);

    let changes = tracker.changes(Some(second)).unwrap();
    assert_eq!(
        listed(&changes),
        [
            ("a.txt", FileStatus::Modified),
            ("gone.txt", FileStatus::Deleted),
            ("sub/b.txt", FileStatus::Modified)
        ]
    );
    assert!(file(&changes, "a.txt")
        .diff
        .unwrap()
        .ends_with("-one\n+two\n"));
    assert!(tracker.changes(Some(9)).is_err());
}

#[test]
fn who_changed_a_file_is_told_with_it() {
    let space = repo();
    space.write("c.txt", "c\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.command(|| space.write("sub/b.txt", "command\n"));
    let job = tracker.begin_command(None).unwrap();
    job.finish(true).unwrap();
    // a job still runs: this is found by the listing itself
    space.write("c.txt", "job or user\n");
    let changes = tracker.changes(None).unwrap();
    assert_eq!(file(&changes, "a.txt").certainty, Certainty::Certain);
    assert_eq!(
        file(&changes, "sub/b.txt").certainty,
        Certainty::DuringCommand
    );
    let c = file(&changes, "c.txt");
    assert!(matches!(c.certainty, Certainty::Unclear { .. }), "{c:?}");
    assert!(changes.files.iter().all(|f| !f.mixed && !f.changed_since));

    // the user's own files are not listed, an edit of the session's file is told
    tracker.background_ended().unwrap();
    space.write("mine.txt", "user\n");
    space.write("a.txt", "user\n");
    let changes = tracker.changes(None).unwrap();
    assert_eq!(changes.files.len(), 3);
    let a = file(&changes, "a.txt");
    assert!(a.changed_since && !a.mixed);
    assert!(a.diff.unwrap().ends_with("-a\n+agent\n"));
    tracker.tool(&space, "a.txt", "user and agent\n");
    let a = file(&tracker.changes(None).unwrap(), "a.txt");
    assert!(a.mixed && !a.changed_since);
}

#[test]
fn a_binary_file_is_listed_without_its_bytes() {
    let space = repo();
    space.write("old.bin", b"\0one");
    space.write("latin.txt", b"caf\xe9\n");
    space.write("same.bin", b"\0same");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("old.bin", b"\0two");
        space.write("latin.txt", b"th\xe9\n");
        std::fs::rename(space.root.join("same.bin"), space.root.join("sub/same.bin")).unwrap();
    });
    let changes = tracker.changes(None).unwrap();
    for name in ["old.bin", "latin.txt"] {
        let found = file(&changes, name);
        assert!(found.binary, "{name}");
        assert_eq!((found.added, found.removed), (None, None));
        assert_eq!(
            found.diff.unwrap(),
            format!("diff --git a/{name} b/{name}\nBinary files a/{name} and b/{name} differ\n")
        );
    }
    let renamed = file(&changes, "sub/same.bin");
    assert_eq!(renamed.status, FileStatus::Renamed);
    apply(&space.root, &renamed.diff.unwrap(), &["-R"]).unwrap();
    assert!(space.root.join("same.bin").exists());
}

#[test]
fn a_file_that_names_credentials_shows_no_content() {
    let space = repo();
    space.write(".env", "TOKEN=before-secret\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, ".env", "TOKEN=after-secret, longer\n");
    tracker.command(|| space.write("deploy.pem", "command-secret\n"));
    let changes = tracker.changes(None).unwrap();
    assert_eq!(
        listed(&changes),
        [
            (".env", FileStatus::Modified),
            ("deploy.pem", FileStatus::Created)
        ]
    );
    for found in &changes.files {
        assert_eq!(found.diff, None);
        assert_eq!(found.added, None);
        assert!(found.omitted.as_ref().unwrap().contains("credentials"));
    }
    let json = serde_json::to_string(&changes).unwrap();
    assert!(!json.contains("secret"), "{json}");
}

#[test]
fn diffs_are_bounded_and_say_so() {
    let space = repo();
    let tracker = space.tracker_with(
        "s",
        Limits {
            diff_file_bytes: 1024,
            diff_bytes: 1536,
            ..Limits::default()
        },
    );
    tracker.turn();
    tracker.tool(&space, "1.txt", &"x\n".repeat(250));
    tracker.tool(&space, "2.txt", &"y\n".repeat(250));
    tracker.tool(&space, "3.txt", "small\n");
    tracker.tool(&space, "4.txt", &"z\n".repeat(600));
    tracker.tool(&space, "5.txt", &"w\n".repeat(16 * 1024));
    let changes = tracker.changes(None).unwrap();
    let said = |name: &str| file(&changes, name).omitted;
    assert_eq!(said("1.txt"), None);
    assert_eq!(
        said("2.txt").unwrap(),
        "the diffs of all files are longer than 2 KiB"
    );
    // a later one that fits is there
    assert_eq!(said("3.txt"), None);
    assert_eq!(said("4.txt").unwrap(), "its diff is longer than 1 KiB");
    // the lines are counted all the same
    assert_eq!(file(&changes, "4.txt").added, Some(600));
    assert_eq!(said("5.txt").unwrap(), "it is too large to be compared");
    assert_eq!(file(&changes, "5.txt").added, None);
    assert!(changes.combined_diff().len() <= 1536);
}

#[test]
fn several_folders_are_told_apart() {
    let (one, two) = (repo(), plain());
    two.write("a.txt", "a\n");
    let tracker = ChangeTracker::open(
        &one.sessions("s"),
        "s",
        &[one.root.clone(), two.root.clone()],
        Limits::default(),
    )
    .unwrap();
    tracker.turn();
    tracker.tool(&one, "a.txt", "one\n");
    let single = tracker.changes(None).unwrap().combined_diff();
    assert!(single.starts_with("diff --git"), "{single}");
    tracker.command(|| {
        two.write("a.txt", "two\n");
        // the same bytes gone here and new there are no rename: no diff holds both folders
        std::fs::rename(one.root.join("sub/b.txt"), two.root.join("b.txt")).unwrap();
    });
    let changes = tracker.changes(None).unwrap();
    assert!(changes
        .files
        .iter()
        .all(|f| f.status != FileStatus::Renamed));
    let patch = changes.combined_diff();
    let mut parts: Vec<&str> = patch.split("# folder: ").skip(1).collect();
    assert_eq!(parts.len(), 2, "{patch}");
    for space in [&one, &two] {
        let name = space.root.to_string_lossy().replace('\\', "/");
        let at = parts
            .iter()
            .position(|part| part.starts_with(&name))
            .unwrap();
        let (_, diff) = parts.remove(at).split_once('\n').unwrap();
        apply(&space.root, diff, &["-R"]).unwrap();
        assert_eq!(space.read("a.txt").unwrap(), "a\n");
    }
}

#[cfg(unix)]
#[test]
fn modes_and_links_are_in_the_diff() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let space = repo();
    let at = |name: &str| space.root.join(name);
    let set = |name: &str, mode: u32| {
        std::fs::set_permissions(at(name), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set("a.txt", 0o644);
    set("sub/b.txt", 0o644);
    space.write("becomes.txt", "file\n");
    symlink("a.txt", at("link")).unwrap();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        set("a.txt", 0o755);
        set("sub/b.txt", 0o600);
        std::fs::remove_file(at("link")).unwrap();
        symlink("sub/b.txt", at("link")).unwrap();
        std::fs::remove_file(at("becomes.txt")).unwrap();
        symlink("a.txt", at("becomes.txt")).unwrap();
    });
    let changes = tracker.changes(None).unwrap();
    assert_eq!(
        file(&changes, "a.txt").diff.unwrap(),
        "diff --git a/a.txt b/a.txt\nold mode 100644\nnew mode 100755\n"
    );
    // git has no word for this one
    let private = file(&changes, "sub/b.txt");
    assert_eq!(private.diff, None);
    assert_eq!(
        private.omitted.unwrap(),
        "only its permissions changed, from 644 to 600"
    );
    apply(&space.root, &changes.combined_diff(), &["-R"]).unwrap();
    assert_eq!(std::fs::read_link(at("link")).unwrap(), Path::new("a.txt"));
    assert_eq!(space.read("becomes.txt").unwrap(), "file\n");
    assert!(!at("becomes.txt").is_symlink());
    let mode = std::fs::metadata(at("a.txt")).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_text_is_quoted_byte_for_byte() {
    use std::os::unix::ffi::OsStrExt;
    let space = repo();
    let name = std::ffi::OsStr::from_bytes(b"n\xff\n.txt");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| std::fs::write(space.root.join(name), "x\n").unwrap());
    let patch = tracker.changes(None).unwrap().combined_diff();
    assert!(patch.contains(r#"+++ "b/n\377\n.txt""#), "{patch}");
    apply(&space.root, &patch, &["-R"]).unwrap();
    assert!(!space.root.join(name).exists());
}

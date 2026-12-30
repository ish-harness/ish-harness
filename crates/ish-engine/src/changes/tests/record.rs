//! What is recorded, and whose it is said to be.

use super::*;

/// The state in short: its text (its size when it is not copied), its kind otherwise.
fn short(tracker: &ChangeTracker, state: Option<&State>) -> String {
    match state {
        None => "running".into(),
        Some(State::Absent) => "-".into(),
        Some(State::Unknown(_)) => "?".into(),
        Some(State::Other(what)) => format!("({what})"),
        Some(State::Link { target, .. }) => format!("->{}", paths::shown(target)),
        Some(State::File {
            id: ContentId::Sha(name),
            uncopied: None,
            ..
        }) => match tracker.inner.objects.get(name) {
            Ok(bytes) if bytes.len() < 40 => String::from_utf8_lossy(&bytes).trim_end().into(),
            Ok(bytes) => format!("{} bytes", bytes.len()),
            Err(why) => why.to_string(),
        },
        Some(State::File { size, .. }) => format!("uncopied {size}"),
    }
}

/// Every recorded change: `<path> <source> <before> => <after>`.
fn log(space: &Space, tracker: &ChangeTracker) -> Vec<String> {
    let live = tracker.inner.lock().unwrap();
    let root = paths::stored(&space.root).unwrap();
    let mut lines = Vec::new();
    for change in live.journal.changes(0).unwrap() {
        let path = paths::relative(&change.path, &root).unwrap_or(&change.path);
        lines.push(format!(
            "{} {} {} => {}",
            paths::shown_below(path),
            serde_json::to_value(change.source)
                .unwrap()
                .as_str()
                .unwrap(),
            short(tracker, Some(&change.before)),
            short(tracker, change.after.as_ref()),
        ));
    }
    lines
}

/// Whether some file in the store folder holds `needle`.
fn stored_anywhere(space: &Space, needle: &[u8]) -> bool {
    everything(&space.store)
        .values()
        .any(|bytes| bytes.windows(needle.len()).any(|part| part == needle))
}

fn unknown(tracker: &ChangeTracker) -> Vec<String> {
    let all = tracker.checkpoints().unwrap();
    let all = all.into_iter().flat_map(|one| one.unknown);
    all.map(|why| why.to_string()).collect()
}

#[test]
fn a_command_that_changes_every_kind_of_file() {
    let space = repo();
    space.write("untracked.txt", "u\n");
    space.write("ignored.log", "i\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "a2\n");
        space.write("untracked.txt", "u2\n");
        space.write("ignored.log", "i2\n");
        space.write("made.txt", "m\n");
        std::fs::remove_file(space.root.join("sub/b.txt")).unwrap();
        // the same bytes again
        space.write(".gitignore", "*.log\n");
    });
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt command a => a2",
            "made.txt command - => m",
            "sub/b.txt command b => -",
            "untracked.txt command u => u2",
        ]
    );
}

#[test]
fn an_ignored_file_the_command_unignores_is_not_called_created() {
    for how in ["rules", "exclude", "global", "add"] {
        let space = repo();
        space.write("mine.log", "mine\n");
        let excludes = space.store.with_file_name("excludes");
        if how == "exclude" {
            space.write(".gitignore", "");
            space.write(".git/info/exclude", "*.log\n");
        }
        if how == "global" {
            space.write(".gitignore", "");
            std::fs::write(&excludes, "*.log\n").unwrap();
            run(
                &space.root,
                &["config", "core.excludesFile", excludes.to_str().unwrap()],
            );
        }
        // older than the command by more than the clock's ticks
        later(40);
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| match how {
            "rules" => space.write(".gitignore", "\n"),
            "exclude" => space.write(".git/info/exclude", "\n"),
            "global" => {
                run(&space.root, &["config", "--unset", "core.excludesFile"]);
            }
            _ => {
                run(&space.root, &["add", "-f", "mine.log"]);
            }
        });
        let log = log(&space, &tracker);
        assert!(
            log.contains(&"mine.log command ? => mine".to_string()),
            "{how}: {log:?}"
        );
        // not even when it is named
        assert_eq!(
            tracker.back_named(&space, first, &["mine.log"]),
            pairs(&[("mine.log", "leave")])
        );
        assert_eq!(space.read("mine.log").unwrap(), "mine\n");
    }
}

#[test]
fn a_file_that_becomes_ignored_or_untracked_is_not_called_deleted() {
    let space = repo();
    space.write("notes.txt", "n\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write(".gitignore", "*.txt\n");
        run(&space.root, &["rm", "-q", "--cached", "a.txt"]);
        space.write("sub/b.txt", "b2\n");
    });
    assert_eq!(
        log(&space, &tracker),
        [
            ".gitignore command *.log => *.txt",
            "sub/b.txt command b => b2"
        ]
    );
    // and it is watched from then on
    tracker.command(|| space.write("notes.txt", "n2\n"));
    assert_eq!(
        log(&space, &tracker).last().unwrap(),
        "notes.txt command n => n2"
    );
}

#[test]
fn a_file_tool_records_an_ignored_file_and_a_later_command_on_it() {
    let space = repo();
    space.write("x.log", "x\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {});
    tracker.tool(&space, "x.log", "x2\n");
    tracker.command(|| space.write("x.log", "x3\n"));
    assert_eq!(
        log(&space, &tracker),
        ["x.log file_tool x => x2", "x.log command x2 => x3"]
    );
}

#[test]
fn credentials_never_reach_the_store() {
    for space in [repo(), plain()] {
        const SECRET: &str = "hunter2-not-for-the-store";
        for name in [".env", "sub/.env.local", "server.PEM", "id_rsa"] {
            space.write(name, SECRET);
        }
        if space.root.join(".git").exists() {
            run(&space.root, &["add", "id_rsa"]);
            run(&space.root, &["commit", "-q", "-m", "oops"]);
        }
        space.write(".env.example", "plain\n");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| {
            space.write(".env", format!("{SECRET} 2"));
            std::fs::remove_file(space.root.join("id_rsa")).unwrap();
        });
        tracker.tool(&space, "server.PEM", &format!("{SECRET} 3"));
        tracker.tool(&space, ".env.example", "plain 2\n");
        assert!(!stored_anywhere(&space, SECRET.as_bytes()));
        assert_eq!(
            log(&space, &tracker),
            [
                ".env command uncopied 25 => uncopied 27",
                "id_rsa command uncopied 25 => -",
                "server.PEM file_tool uncopied 25 => uncopied 27",
                ".env.example file_tool plain => plain 2",
            ]
        );
        assert_eq!(
            tracker.back(first, true),
            pairs(&[
                (".env", "unavailable"),
                (".env.example", "restored"),
                ("id_rsa", "unavailable"),
                ("server.PEM", "unavailable")
            ])
        );
        assert!(!stored_anywhere(&space, SECRET.as_bytes()));
    }
}

#[test]
fn large_and_binary_files() {
    let space = repo();
    let limits = Limits {
        file_bytes: 1000,
        ..Limits::default()
    };
    space.write("big.bin", vec![1u8; 2000]);
    space.write("small.bin", [0u8, 255, 1]);
    let tracker = space.tracker_with("s", limits);
    let first = tracker.turn();
    tracker.command(|| {
        space.write("big.bin", vec![2u8; 2000]);
        space.write("small.bin", [9u8, 0, 7]);
        space.write("a.txt", vec![b'x'; 3000]);
    });
    assert!(!stored_anywhere(&space, &[1u8; 1500]));
    assert_eq!(
        tracker.back(first, true),
        pairs(&[
            // what is there now could not be kept
            ("a.txt", "unavailable"),
            ("big.bin", "unavailable"),
            ("small.bin", "restored")
        ])
    );
    assert_eq!(
        std::fs::read(space.root.join("small.bin")).unwrap(),
        [0, 255, 1]
    );
    assert_eq!(space.read("a.txt").unwrap().len(), 3000);
}

#[cfg(unix)]
#[test]
fn modes_and_links() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let space = repo();
    symlink("a.txt", space.root.join("link")).unwrap();
    std::fs::create_dir(space.root.join("dir")).unwrap();
    space.write("dir/in.txt", "in\n");
    let outside = space.store.with_file_name("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("in.txt"), "theirs\n").unwrap();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| {
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(space.root.join("a.txt"), mode).unwrap();
        std::fs::remove_file(space.root.join("link")).unwrap();
        symlink("sub/b.txt", space.root.join("link")).unwrap();
        std::fs::remove_dir_all(space.root.join("dir")).unwrap();
        symlink(&outside, space.root.join("dir")).unwrap();
    });
    let shown = format!("dir command - => ->{}", outside.display());
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt command a => a",
            shown.as_str(),
            "dir/in.txt command in => -",
            "link command ->a.txt => ->sub/b.txt",
        ]
    );
    // nothing is written through the link
    let done = tracker.back(first, true);
    assert!(
        done.contains(&("dir/in.txt".into(), "blocked".into())),
        "{done:?}"
    );
    assert_eq!(std::fs::read(outside.join("in.txt")).unwrap(), b"theirs\n");
    let mode = std::fs::metadata(space.root.join("a.txt")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o111, 0);
}

#[test]
fn nested_repositories_and_submodules_are_watched() {
    let space = repo();
    let library = repo();
    let from = library.root.to_str().unwrap();
    run(
        &space.root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            from,
            "lib",
        ],
    );
    run(&space.root, &["commit", "-q", "-m", "lib"]);
    run(&space.root, &["init", "-q", "-b", "main", "own"]);
    space.write("own/o.txt", "o\n");
    space.write("own/.gitignore", "*.tmp\n");
    space.write("own/old.tmp", "old\n");
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| {
        space.write("lib/a.txt", "lib2\n");
        space.write("own/o.txt", "o2\n");
        space.write("own/skip.tmp", "t\n");
    });
    assert_eq!(
        log(&space, &tracker),
        ["lib/a.txt command a => lib2", "own/o.txt command o => o2"]
    );
    let back = [("lib/a.txt", "restored"), ("own/o.txt", "restored")];
    assert_eq!(tracker.back(first, true), pairs(&back));
    assert_eq!(space.read("lib/a.txt").unwrap(), "a\n");
}

#[test]
fn a_nested_repository_that_loses_its_git_folder_keeps_its_files() {
    let space = repo();
    run(&space.root, &["init", "-q", "own"]);
    space.write("own/o.txt", "o\n");
    space.write("own/secret.dat", "s\n");
    space.write("own/.git/info/exclude", "*.dat\n");
    later(40);
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| std::fs::remove_dir_all(space.root.join("own/.git")).unwrap());
    // the outer repository lists what the inner one ignored
    assert_eq!(log(&space, &tracker), ["own/secret.dat command ? => s"]);
    tracker.back(first, true);
    tracker.back_named(&space, first, &["own/secret.dat"]);
    assert_eq!(space.read("own/o.txt").unwrap(), "o\n");
    assert_eq!(space.read("own/secret.dat").unwrap(), "s\n");
}

#[test]
fn a_folder_its_outer_repository_ignores_is_watched_as_a_plain_one() {
    let space = repo();
    space.write(".gitignore", "build/\n");
    space.write("build/ws/f.txt", "f\n");
    let inner = space.root.join("build/ws");
    let tracker = ChangeTracker::open(
        &space.sessions("s"),
        "s",
        std::slice::from_ref(&inner),
        Limits::default(),
    )
    .unwrap();
    tracker.turn();
    tracker.command(|| space.write("build/ws/f.txt", "f2\n"));
    assert_eq!(log(&space, &tracker), ["build/ws/f.txt command f => f2"]);
}

#[test]
fn a_workspace_below_the_top_of_its_repository() {
    let space = repo();
    let inner = space.root.join("sub");
    let tracker = ChangeTracker::open(
        &space.sessions("s"),
        "s",
        std::slice::from_ref(&inner),
        Limits::default(),
    )
    .unwrap();
    let first = tracker.turn();
    tracker.command(|| {
        space.write("sub/b.txt", "b2\n");
        space.write("a.txt", "outside\n");
    });
    assert_eq!(log(&space, &tracker), ["sub/b.txt command b => b2"]);
    // a file tool that reaches outside is listed, not copied and not restored
    tracker.tool(&space, "a.txt", "outside again\n");
    assert_eq!(
        log(&space, &tracker)[1],
        "a.txt file_tool uncopied 8 => uncopied 14"
    );
    assert!(!stored_anywhere(&space, b"outside again"));
    let done = tracker.back(first, true);
    assert_eq!(
        done.iter()
            .filter(|(_, what)| what == "unavailable")
            .count(),
        1
    );
    assert_eq!(space.read("a.txt").unwrap(), "outside again\n");
}

#[test]
fn sparse_assumed_and_unmerged_entries() {
    let space = many(5);
    space.write("c.txt", "base\n");
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "c"]);
    run(&space.root, &["checkout", "-q", "-b", "other"]);
    space.write("c.txt", "theirs\n");
    run(&space.root, &["commit", "-q", "-am", "theirs"]);
    run(&space.root, &["checkout", "-q", "main"]);
    space.write("c.txt", "ours\n");
    run(&space.root, &["commit", "-q", "-am", "ours"]);
    let merge = Command::new("git")
        .current_dir(&space.root)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "-q",
            "other",
        ])
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let assume = ["update-index", "--assume-unchanged", "a.txt"];
    run(&space.root, &assume);
    space.write("a.txt", "hidden\n");
    let skip = ["update-index", "--skip-worktree", "many/0001.txt"];
    run(&space.root, &skip);
    std::fs::remove_file(space.root.join("many/0001.txt")).unwrap();
    let unmerged = space.read("c.txt").unwrap();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| {});
    assert_eq!(log(&space, &tracker), [""; 0]);
    tracker.command(|| {
        space.write("a.txt", "agent\n");
        space.write("c.txt", "agent\n");
    });
    assert_eq!(log(&space, &tracker)[0], "a.txt command hidden => agent");
    assert_eq!(tracker.back(first, true).len(), 2);
    assert_eq!(space.read("a.txt").unwrap(), "hidden\n");
    assert_eq!(space.read("c.txt").unwrap(), unmerged);
    assert!(space.read("many/0001.txt").is_none());
}

/// Files whose git object holds other bytes than the file: a restore must bring back the file's.
#[test]
fn converted_files_are_recorded_byte_for_byte() {
    for how in ["autocrlf", "attribute", "stale"] {
        let space = many(250);
        match how {
            "autocrlf" => {
                run(&space.root, &["config", "core.autocrlf", "true"]);
            }
            "attribute" => {
                space.write(".gitattributes", "*.txt text eol=crlf\n");
                run(&space.root, &["add", "."]);
                run(&space.root, &["commit", "-q", "-m", "attributes"]);
            }
            // checked out with conversion, which is off now
            _ => {
                run(&space.root, &["config", "core.autocrlf", "true"]);
            }
        }
        std::fs::remove_dir_all(space.root.join("many")).unwrap();
        run(&space.root, &["checkout", "-q", "--", "many"]);
        if how == "stale" {
            run(&space.root, &["config", "core.autocrlf", "false"]);
        }
        assert_eq!(space.read("many/0007.txt").unwrap(), "file 7\r\n", "{how}");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| space.write("many/0007.txt", "agent\n"));
        tracker.back(first, true);
        assert_eq!(space.read("many/0007.txt").unwrap(), "file 7\r\n", "{how}");
    }
}

#[test]
fn a_branch_change_and_touched_files_in_a_large_repository() {
    let space = many(300);
    run(&space.root, &["checkout", "-q", "-b", "other"]);
    for at in 0..250 {
        space.write(&format!("many/{at:04}.txt"), format!("other {at}\n"));
    }
    space.write("only/there.txt", "t\n");
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "other"]);
    run(&space.root, &["checkout", "-q", "main"]);
    let tracker = space.tracker("s");
    let first = tracker.turn();
    // every file is written again, as it was
    tracker.command(|| {
        for at in 0..300 {
            space.write(&format!("many/{at:04}.txt"), format!("file {at}\n"));
        }
    });
    assert_eq!(log(&space, &tracker), [""; 0]);
    tracker.command(|| {
        run(&space.root, &["checkout", "-q", "other"]);
    });
    let changed = log(&space, &tracker);
    assert_eq!(changed.len(), 251, "{changed:?}");
    assert_eq!(changed[0], "many/0000.txt command file 0 => other 0");
    assert_eq!(changed[250], "only/there.txt command - => t");
    let report = tracker
        .restore(
            first,
            &Selection {
                paths: None,
                include_command_changes: true,
            },
        )
        .unwrap();
    assert!(report.notes.iter().any(|note| note.contains("HEAD of")));
    assert_eq!(space.read("many/0007.txt").unwrap(), "file 7\n");
    assert_eq!(
        run(&space.root, &["branch", "--show-current"]).trim(),
        "other"
    );
}

/// Another file of the same length and date takes a file's place, or it is overwritten and its
/// date set back: a change of a command is undone, and one of the user is not.
#[test]
fn a_file_replaced_by_one_of_the_same_length_and_time_is_seen() {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
    for rename in [true, false] {
        for space in [repo(), plain()] {
            let date = |name: &str| {
                std::fs::File::options()
                    .write(true)
                    .open(space.root.join(name))
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            };
            let replace = |text: &str| {
                let name = if rename { "z.txt" } else { "a.txt" };
                space.write(name, text);
                date(name);
                if rename {
                    std::fs::rename(space.root.join(name), space.root.join("a.txt")).unwrap();
                }
            };
            space.write("a.txt", "a\n");
            date("a.txt");
            let tracker = space.tracker("s");
            let checkpoint = tracker.turn();
            tracker.command(|| {});
            // so long ago that no file is read again for being new
            let age = || tracker.inner.lock().unwrap().age_view();
            age();
            tracker.command(|| replace("z\n"));
            assert_eq!(log(&space, &tracker), ["a.txt command a => z"]);
            let back = tracker.back(checkpoint, true);
            assert_eq!(back, pairs(&[("a.txt", "restored")]), "rename={rename}");
            assert_eq!(space.read("a.txt").unwrap(), "a\n");

            date("a.txt");
            tracker.command(|| {});
            age();
            replace("u\n");
            let checkpoint = tracker.turn();
            tracker.command(|| replace("c\n"));
            let back = tracker.back(checkpoint, true);
            assert_eq!(back, pairs(&[("a.txt", "restored")]), "rename={rename}");
            assert_eq!(space.read("a.txt").unwrap(), "u\n");
        }
    }
}

/// Where the file system tells neither a file's number nor when it changed, a file that looks
/// the same is read again; when there is no time for that, its maker is not known.
#[test]
fn a_file_nothing_proves_unchanged_is_read_again() {
    use super::super::scan::Seen;
    for time in [true, false] {
        let space = plain();
        space.write("z.txt", "before\n");
        let limits = Limits {
            scan_bytes: 7,
            ..Limits::default()
        };
        let tracker = space.tracker_with("s", limits);
        tracker.turn();
        tracker.command(|| {});
        // the user's, and it looks as it did
        space.write("z.txt", "users!\n");
        let path = space.root.join("z.txt");
        let seen = Seen::at(&path).unwrap().1;
        {
            let mut live = tracker.inner.lock().unwrap();
            live.age_view();
            let path = super::super::paths::stored(&path).unwrap();
            let view = &mut live.last.as_mut().unwrap().view;
            view.get_mut(&path).unwrap().seen = Some(seen);
        }
        hooks::UNPROVEN.lock().insert(seen.number());
        if !time {
            space.write("0.txt", "7 bytes");
        }
        let checkpoint = tracker.turn();
        tracker.command(|| space.write("z.txt", "agents\n"));
        hooks::UNPROVEN.lock().remove(&seen.number());
        let back = tracker.back(checkpoint, true);
        let (outcome, text) = if time {
            ("restored", "users!\n")
        } else {
            ("leave", "agents\n")
        };
        assert_eq!(back, pairs(&[("z.txt", outcome)]));
        assert_eq!(space.read("z.txt").unwrap(), text);
    }
}

/// What it costs to look at 50,000 files, which a scan has a limited time for. It is printed
/// also when the test passes.
#[cfg(windows)]
#[test]
#[ignore = "a measurement that writes 50,000 files: run it on purpose"]
fn looking_at_many_files_has_its_cost() {
    use super::super::scan::{each, Seen};
    use std::io::Write as _;
    const FILES: usize = 50_000;
    let space = plain();
    let paths: Vec<PathBuf> = (0..FILES)
        .map(|at| space.root.join(format!("{}/{at}.txt", at % 100)))
        .collect();
    for folder in 0..100 {
        std::fs::create_dir(space.root.join(folder.to_string())).unwrap();
    }
    each(&paths, |path| std::fs::write(path, "x").unwrap());
    let timed = |look: &(dyn Fn(&PathBuf) -> bool + Sync)| {
        let began = std::time::Instant::now();
        assert!(each(&paths, look).into_iter().all(|there| there));
        began.elapsed()
    };
    let proves = |path: &PathBuf| Seen::at(path).unwrap().1.proves();
    let date = |path: &PathBuf| std::fs::symlink_metadata(path).unwrap().is_file();
    // the first round fills the system's cache
    let first = timed(&proves);
    let (dates, seen) = (timed(&date), timed(&proves));
    let mut out = std::io::stderr();
    let _ = writeln!(
        out,
        "{FILES} files: {first:?} the first time, then {seen:?}; {dates:?} for their dates alone"
    );
}

/// What other file systems tell of a file, printed also when the test passes. The volumes are
/// images made for it, which takes an administrator; the share is the machine's own.
#[cfg(windows)]
#[test]
#[ignore = "a measurement that attaches disk images, as an administrator: run it on purpose"]
fn what_other_volumes_tell_of_a_file() {
    use super::super::scan::Seen;
    use std::io::Write as _;
    let space = plain();
    let say = |name: &str, folder: &Path| {
        let path = folder.join("told.txt");
        let told = std::fs::write(&path, "x").and_then(|()| Seen::at(&path));
        let _ = std::fs::remove_file(&path);
        let told = told.map(|(_, seen)| (seen.proves(), seen));
        let _ = writeln!(std::io::stderr(), "{name}: (proves, seen) = {told:?}");
    };
    let part = |script: String| {
        let file = space.root.join("diskpart.txt");
        std::fs::write(&file, script).unwrap();
        let ran = Command::new("diskpart").arg("/s").arg(&file).output();
        ran.is_ok_and(|ran| ran.status.success())
    };
    say("the workspace", &space.root);
    let root = space.root.to_string_lossy().into_owned();
    let plain_root = root.trim_start_matches(r"\\?\");
    if let Some((drive, rest)) = plain_root.split_once(':') {
        say(
            "a share",
            Path::new(&format!(r"\\localhost\{drive}${rest}")),
        );
    }
    for system in ["fat32", "exfat"] {
        let image = format!("{plain_root}\\{system}.vhd");
        let mount = space.root.join(system);
        std::fs::create_dir(&mount).unwrap();
        let at = format!("{plain_root}\\{system}");
        let made = part(format!(
            "create vdisk file=\"{image}\" maximum=64\r\nattach vdisk\r\ncreate partition primary\r\nformat fs={system} quick\r\nassign mount=\"{at}\"\r\n"
        ));
        if made {
            say(system, &mount);
        } else {
            let _ = writeln!(std::io::stderr(), "{system}: no such volume could be made");
        }
        part(format!("select vdisk file=\"{image}\"\r\ndetach vdisk\r\n"));
    }
}

/// A tracked file the user replaced by another of the same length and date: git takes it for the
/// one it holds, and going back must not.
#[test]
fn a_replaced_file_git_takes_for_its_own_goes_back_to_the_users_text() {
    for by_rename in [true, false] {
        let space = many(250);
        // what git compares on Windows
        run(&space.root, &["config", "core.trustctime", "false"]);
        run(&space.root, &["config", "core.checkStat", "minimal"]);
        let path = space.root.join("many/0007.txt");
        let date = std::fs::metadata(&path).unwrap().modified().unwrap()
            - std::time::Duration::from_secs(3600);
        let set_date = |path: &Path| {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(date).unwrap();
        };
        set_date(&path);
        run(&space.root, &["add", "."]);
        run(&space.root, &["update-index", "--refresh"]);
        // The files written until now are settled when the tracker looks, and only the two changed below are
        // not: a file that is not settled is read again at the next look, and a few such files are copied
        // without asking git. (git compares the time of a change by the second.)
        std::thread::sleep(scan::SETTLED_AFTER + std::time::Duration::from_millis(100));
        let text = "users!\n";
        assert_eq!(text.len(), space.read("many/0007.txt").unwrap().len());
        if by_rename {
            let other = space.store.with_file_name("other.txt");
            std::fs::write(&other, text).unwrap();
            set_date(&other);
            std::fs::rename(&other, &path).unwrap();
        } else {
            std::fs::write(&path, text).unwrap();
            set_date(&path);
        }
        assert_eq!(run(&space.root, &["diff-files", "--name-only"]), "");
        // Another program changes a file's metadata only: a link comes and goes.
        #[cfg(unix)]
        {
            let link = space.store.with_file_name("link.txt");
            std::fs::hard_link(space.root.join("many/0009.txt"), &link).unwrap();
            std::fs::remove_file(&link).unwrap();
        }
        // The system may touch a file's metadata at any time (an indexer does). Such a file is copied too: git
        // cannot tell it from a replaced one. So the copies hold what was touched before, and nothing that is
        // still untouched after.
        let copies = || {
            let strict = ["-c", "core.trustctime=true", "-c", "core.checkStat=default"];
            let touched = run(
                &space.root,
                &[&strict[..], &["diff-files", "--name-only"]].concat(),
            );
            let mut names: std::collections::BTreeSet<&str> = touched.lines().collect();
            names.insert("many/0007.txt");
            let length = |name: &&str| std::fs::metadata(space.root.join(name)).unwrap().len();
            names.iter().map(length).sum::<u64>()
        };
        let least = copies();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.command(|| {});
        let most = copies();
        let bytes = tracker.files_bytes();
        assert!(
            (least..=most).contains(&bytes),
            "{bytes} bytes are copied, not {least} to {most}"
        );
        tracker.command(|| space.write("many/0007.txt", "agent\n"));
        tracker.back(checkpoint, true);
        assert_eq!(space.read("many/0007.txt").unwrap(), text);
    }
}

/// On such a file system the notice says so, and an ignore file that looks the same does not
/// count as the same.
#[test]
fn a_volume_that_proves_nothing_is_said_and_its_ignore_rules_are_read() {
    use super::super::scan::Seen;
    let space = repo();
    let limits = Limits {
        scan_bytes: 0,
        ..Limits::default()
    };
    let number = |name: &str| Seen::at(&space.root.join(name)).unwrap().1.number();
    let names = ["a.txt", "sub/b.txt", ".gitignore", ".git/info/exclude"];
    let numbers = names.map(number);
    hooks::UNPROVEN.lock().extend(numbers);
    let tracker = space.tracker_with("s", limits);
    tracker.turn();
    tracker.command(|| {});
    let said: Vec<String> = tracker
        .take_notices()
        .into_iter()
        .map(|n| n.message)
        .collect();
    let rules = |tracker: &ChangeTracker| {
        tracker.command(|| {});
        let live = tracker.inner.lock().unwrap();
        live.last.as_ref().unwrap().rules.clone()
    };
    let tracker = space.tracker("t");
    tracker.turn();
    let one = rules(&tracker);
    let exclude = space.root.join(".git/info/exclude");
    // what it holds counts, not what it looks like
    std::fs::write(&exclude, std::fs::read(&exclude).unwrap()).unwrap();
    let two = rules(&tracker);
    let date = std::fs::metadata(&exclude).unwrap().modified().unwrap();
    let mut text = std::fs::read(&exclude).unwrap();
    text[0] = b'!';
    std::fs::write(&exclude, text).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&exclude)
        .unwrap();
    file.set_modified(date).unwrap();
    let three = rules(&tracker);
    for number in numbers {
        hooks::UNPROVEN.lock().remove(&number);
    }
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("does not tell when a file changed"),
        "{said:?}"
    );
    assert_eq!(one, two);
    assert_ne!(one, three);
}

#[cfg(unix)]
#[test]
fn nothing_the_repository_configures_is_run() {
    use std::os::unix::fs::PermissionsExt;
    let space = repo();
    let ran = space.store.with_file_name("ran");
    let script = space.store.with_file_name("script");
    let text = format!("#!/bin/sh\ntouch '{}'\n", ran.display());
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooks = space.root.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for hook in ["post-index-change", "reference-transaction"] {
        std::fs::copy(&script, hooks.join(hook)).unwrap();
    }
    run(
        &space.root,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    let _ = std::fs::remove_file(&ran);
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| space.write("a.txt", "a2\n"));
    tracker.back(first, true);
    assert!(!ran.exists());
}

#[cfg(unix)]
#[test]
fn odd_file_names() {
    use std::os::unix::ffi::OsStrExt;
    // the file system of macOS takes only UTF-8: a letter with two accents, one of its own
    let bytes: &[u8] = if cfg!(target_os = "macos") {
        b"\xc3\xa9\xcc\x81"
    } else {
        b"\xff\xfe"
    };
    for space in [repo(), plain()] {
        let names: [&[u8]; 6] = [
            b"new\nline",
            b"\"quoted\"",
            b"-n",
            b"tab\t.txt",
            bytes,
            b":(top)x",
        ];
        for name in names {
            let path = space.root.join(std::ffi::OsStr::from_bytes(name));
            std::fs::write(path, "1\n").unwrap();
        }
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| {
            for name in names {
                let path = space.root.join(std::ffi::OsStr::from_bytes(name));
                std::fs::write(path, "2\n").unwrap();
            }
        });
        assert_eq!(log(&space, &tracker).len(), 6);
        assert_eq!(tracker.back(first, true).len(), 6);
        for name in names {
            let path = space.root.join(std::ffi::OsStr::from_bytes(name));
            assert_eq!(std::fs::read(path).unwrap(), b"1\n");
        }
    }
}

#[test]
fn a_plain_folder_over_the_limit_is_said_and_not_read_as_deleted() {
    let space = plain();
    let limits = Limits {
        plain_files: 5,
        ..Limits::default()
    };
    for at in 0..5 {
        space.write(&format!("{at}.txt"), "x\n");
    }
    let tracker = space.tracker_with("s", limits);
    let first = tracker.turn();
    // over the limit during the command: what else it did is not known
    tracker.command(|| {
        space.write("0.txt", "agent\n");
        space.write("more.txt", "more\n");
    });
    assert_eq!(log(&space, &tracker), [""; 0]);
    assert!(unknown(&tracker)[0].contains("more than 5 files"));
    assert_eq!(tracker.unwatched().len(), 1);
    // file tools are recorded all the same
    tracker.tool(&space, "1.txt", "tool\n");
    // back below it: what was there is not new
    later(40);
    tracker.command(|| std::fs::remove_file(space.root.join("2.txt")).unwrap());
    let log = log(&space, &tracker);
    assert!(
        log.contains(&"more.txt command ? => more".into()),
        "{log:?}"
    );
    assert!(log.contains(&"1.txt file_tool x => tool".into()), "{log:?}");
    let done = tracker.back(first, true);
    assert!(
        done.contains(&("1.txt".into(), "restored".into())),
        "{done:?}"
    );
    assert_eq!(space.read("more.txt").unwrap(), "more\n");
}

#[test]
fn dependency_and_cache_folders_of_a_plain_folder_are_not_watched() {
    let space = plain();
    space.write("a.txt", "a\n");
    space.write("node_modules/m/i.js", "m\n");
    space.write("target/CACHEDIR.TAG", "Signature: x\n");
    space.write("target/out", "o\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("node_modules/m/i.js", "m2\n");
        space.write("target/out", "o2\n");
        space.write("a.txt", "a2\n");
        space.write("node_modules/n/i.js", "n\n");
    });
    assert_eq!(log(&space, &tracker), ["a.txt command a => a2"]);
    assert_eq!(tracker.unwatched().len(), 2);
    assert!(unknown(&tracker).is_empty());
}

#[test]
fn several_folders_with_and_without_git() {
    let (space, other) = (repo(), plain());
    other.write("p.txt", "p\n");
    // a repository inside the folder without git
    run(&other.root, &["init", "-q", "in"]);
    other.write("in/r.txt", "r\n");
    let folders = [
        space.root.clone(),
        other.root.clone(),
        // already watched with the first
        space.root.join("sub"),
    ];
    let tracker =
        ChangeTracker::open(&space.sessions("s"), "s", &folders, Limits::default()).unwrap();
    let first = tracker.turn();
    tracker.command(|| {
        space.write("sub/b.txt", "b2\n");
        other.write("p.txt", "p2\n");
        other.write("in/r.txt", "r2\n");
    });
    assert_eq!(log(&space, &tracker).len(), 3);
    assert_eq!(tracker.back(first, true).len(), 3);
    assert_eq!(other.read("p.txt").unwrap(), "p\n");
    assert_eq!(other.read("in/r.txt").unwrap(), "r\n");

    // the second folder is taken away: nothing is deleted, and nothing in it is restored
    tracker.command(|| other.write("p.txt", "p3\n"));
    tracker
        .set_folders(std::slice::from_ref(&space.root))
        .unwrap();
    let second = tracker.turn();
    tracker.command(|| space.write("a.txt", "a2\n"));
    assert_eq!(
        log(&space, &tracker).last().unwrap(),
        "a.txt command a => a2"
    );
    assert!(tracker.back(second, true).len() == 1);
    let done = tracker.back(first, true);
    assert!(
        done.iter().any(|(_, what)| what == "unavailable"),
        "{done:?}"
    );
    assert_eq!(other.read("p.txt").unwrap(), "p3\n");
}

#[test]
fn a_folder_of_the_session_that_disappears() {
    let space = plain();
    space.write("a.txt", "a\n");
    let tracker = space.tracker("s");
    tracker.turn();
    let away = space.root.with_file_name("away");
    tracker.command(|| std::fs::rename(&space.root, &away).unwrap());
    assert_eq!(log(&space, &tracker), [""; 0]);
    assert!(unknown(&tracker)[0].contains("the folder is not there"));
    std::fs::rename(&away, &space.root).unwrap();
    tracker.command(|| {});
    assert_eq!(log(&space, &tracker), [""; 0]);
}

#[test]
fn a_file_that_changes_while_it_is_read() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let path = space.root.join("a.txt");
    // written once during the first reading: the second one counts
    let mut writes = 1;
    let target = path.clone();
    hooks::set(Some(Box::new(move |step, at| {
        if step == "read" && at == target && writes > 0 {
            writes -= 1;
            std::fs::write(at, "longer than before\n").unwrap();
        }
    })));
    let watch = tracker.watch_file(&path, None).unwrap();
    hooks::set(None);
    space.write("a.txt", "agent\n");
    watch.finish().unwrap();
    assert_eq!(
        log(&space, &tracker),
        ["a.txt file_tool longer than before => agent"]
    );
    // written during every reading: no copy, said so
    let mut count = 0;
    hooks::set(Some(Box::new(move |step, at| {
        if step == "read" {
            count += 1;
            std::fs::write(at, "x".repeat(count)).unwrap();
        }
    })));
    let watch = tracker.watch_file(&path, None).unwrap();
    hooks::set(None);
    space.write("a.txt", "agent\n");
    watch.finish().unwrap();
    assert!(log(&space, &tracker)[1].starts_with("a.txt file_tool uncopied"));
}

#[test]
fn copies_that_cannot_be_written_stop_no_call_and_are_said() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    std::fs::write(space.copies(), "in the way").unwrap();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.command(|| space.write("sub/b.txt", "agent\n"));
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt file_tool uncopied 2 => uncopied 6",
            "sub/b.txt command uncopied 2 => uncopied 6"
        ]
    );
    assert_eq!(
        tracker.back(first, true),
        pairs(&[("a.txt", "unavailable"), ("sub/b.txt", "unavailable")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
}

#[test]
fn another_sessions_file_tools_during_a_command() {
    let space = repo();
    let (ours, theirs) = (space.tracker("ours"), space.tracker("theirs"));
    let first = ours.turn();
    theirs.turn();
    ours.command(|| {
        space.write("a.txt", "ours\n");
        theirs.tool(&space, "sub/b.txt", "theirs\n");
        theirs.tool(&space, "new.txt", "theirs\n");
        // both
        theirs.tool(&space, "both.txt", "theirs\n");
        space.write("both.txt", "ours\n");
    });
    assert_eq!(
        log(&space, &ours),
        [
            "a.txt command a => ours",
            "both.txt other_session - => ours"
        ]
    );
    // even when it is named, what may be another session's stays
    ours.back_named(&space, first, &["both.txt", "sub/b.txt", "new.txt"]);
    assert_eq!(space.read("both.txt").unwrap(), "ours\n");
    assert_eq!(space.read("sub/b.txt").unwrap(), "theirs\n");
    assert_eq!(space.read("new.txt").unwrap(), "theirs\n");
    // a call of theirs that has not ended
    let watch = theirs.watch_file(&space.root.join("a.txt"), None).unwrap();
    ours.command(|| space.write("a.txt", "whose\n"));
    watch.finish().unwrap();
    assert_eq!(
        log(&space, &ours).last().unwrap(),
        "a.txt other_session ours => whose"
    );
}

#[test]
fn two_sessions_whose_commands_overlap() {
    let space = repo();
    let (ours, theirs) = (space.tracker("ours"), space.tracker("theirs"));
    ours.turn();
    theirs.turn();
    let our = ours.begin_command(None).unwrap();
    space.write("a.txt", "before theirs\n");
    let their = theirs.begin_command(None).unwrap();
    space.write("sub/b.txt", "whose\n");
    our.finish(false).unwrap();
    space.write("late.txt", "after ours\n");
    their.finish(false).unwrap();
    for (tracker, what) in [(&ours, "a.txt"), (&theirs, "late.txt")] {
        let log = log(&space, tracker);
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log.iter().any(|line| line.starts_with(what)));
        assert!(
            log.iter().all(|line| line.contains(" other_session ")),
            "{log:?}"
        );
    }
    // one after the other they do not meet
    later(5);
    ours.command(|| space.write("a.txt", "ours\n"));
    assert_eq!(
        log(&space, &ours).last().unwrap(),
        "a.txt command before theirs => ours"
    );
    later(5);
    theirs.command(|| {});
    assert_eq!(log(&space, &theirs).len(), 2);
}

#[test]
fn another_sessions_background_job_during_a_command() {
    let space = repo();
    let (ours, theirs) = (space.tracker("ours"), space.tracker("theirs"));
    ours.turn();
    theirs.turn();
    theirs.begin_command(None).unwrap().finish(true).unwrap();
    later(5);
    ours.command(|| space.write("a.txt", "whose\n"));
    assert_eq!(log(&space, &ours), ["a.txt other_session a => whose"]);
    theirs.background_ended().unwrap();
    later(5);
    ours.command(|| space.write("a.txt", "ours\n"));
    assert_eq!(
        log(&space, &ours).last().unwrap(),
        "a.txt command whose => ours"
    );
    // its next command tells as well that the job is gone
    theirs.begin_command(None).unwrap().finish(true).unwrap();
    theirs.command(|| {});
    later(5);
    ours.command(|| space.write("a.txt", "again\n"));
    assert_eq!(
        log(&space, &ours).last().unwrap(),
        "a.txt command ours => again"
    );
}

#[test]
fn what_changes_while_a_background_job_runs_is_unclear() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    let watch = tracker.begin_command(None).unwrap();
    space.write("a.txt", "command\n");
    watch.finish(true).unwrap();
    space.write("sub/b.txt", "job or user\n");
    tracker.background_ended().unwrap();
    space.write("late.txt", "user\n");
    tracker.command(|| {});
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt command a => command",
            "sub/b.txt background_job b => job or user"
        ]
    );
    assert_eq!(
        tracker.back(first, true),
        pairs(&[("a.txt", "restored"), ("sub/b.txt", "leave")])
    );
}

#[test]
fn a_file_tool_and_a_second_command_during_a_command() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    let one = tracker.begin_command(None).unwrap();
    space.write("a.txt", "command\n");
    tracker.tool(&space, "a.txt", "tool\n");
    tracker.tool(&space, "made.txt", "tool\n");
    let two = tracker.begin_command(None).unwrap();
    space.write("sub/b.txt", "either\n");
    one.finish(false).unwrap();
    space.write("a.txt", "second\n");
    two.finish(false).unwrap();
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt overlap a => command",
            "a.txt file_tool command => tool",
            "made.txt file_tool - => tool",
            "sub/b.txt command b => either",
            "a.txt command tool => second",
        ]
    );
    // whether the command or the user wrote what the file tool found is not known
    assert_eq!(
        tracker.back(first, true),
        pairs(&[
            ("a.txt", "conflict"),
            ("made.txt", "removed"),
            ("sub/b.txt", "restored")
        ])
    );
    assert_eq!(space.read("a.txt").unwrap(), "second\n");
}

#[test]
fn a_command_that_ends_while_a_file_tool_writes() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    let command = tracker.begin_command(None).unwrap();
    let tool = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    space.write("a.txt", "tool\n");
    command.finish(false).unwrap();
    tool.finish().unwrap();
    assert_eq!(log(&space, &tracker), ["a.txt file_tool a => tool"]);
    assert_eq!(tracker.back(first, false), pairs(&[("a.txt", "restored")]));
}

#[test]
fn a_file_tool_that_removes_a_folder() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.tool_with(&space, "sub", || {
        std::fs::remove_dir_all(space.root.join("sub")).unwrap();
    });
    let log = log(&space, &tracker);
    assert!(log.contains(&"sub/b.txt command b => -".into()), "{log:?}");
    tracker.back(first, true);
    assert_eq!(space.read("sub/b.txt").unwrap(), "b\n");
}

#[test]
fn cancelled_calls() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    let path = space.root.join("a.txt");
    // it had written
    let watch = tracker.watch_file(&path, None).unwrap();
    space.write("a.txt", "agent\n");
    drop(watch);
    // it had not, and never did
    drop(tracker.watch_file(&path, None).unwrap());
    // a command
    let watch = tracker.begin_command(None).unwrap();
    space.write("sub/b.txt", "agent\n");
    drop(watch);
    assert_eq!(
        log(&space, &tracker),
        ["a.txt file_tool a => agent", "sub/b.txt command b => agent"]
    );
    // it wrote after it was cancelled
    let watch = tracker.watch_file(&path, None).unwrap();
    drop(watch);
    space.write("a.txt", "late\n");
    assert_eq!(
        log(&space, &tracker).last().unwrap(),
        "a.txt interrupted agent => late"
    );
    assert_eq!(
        tracker.back(first, true),
        pairs(&[("a.txt", "conflict"), ("sub/b.txt", "restored")])
    );
}

#[test]
fn a_cancelled_call_that_cannot_be_written_down_is_written_down_later() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let one = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    let two = tracker
        .watch_file(&space.root.join("sub/b.txt"), None)
        .unwrap();
    space.write("a.txt", "agent\n");
    space.write("sub/b.txt", "agent\n");
    let db = rusqlite::Connection::open(space.file()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no BEFORE UPDATE ON ui_file_changes BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .unwrap();
    drop(one);
    drop(two);
    assert!(tracker.checkpoints().is_err());
    db.execute_batch("DROP TRIGGER no").unwrap();
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt file_tool a => agent",
            "sub/b.txt file_tool b => agent"
        ]
    );
}

/// The journal can fail while the call's own end is written, or while an earlier call's end that
/// waits is, before it.
#[test]
fn a_returned_call_that_cannot_be_written_down_is_written_down_later() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let cancelled = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    let returned = tracker
        .watch_file(&space.root.join("sub/b.txt"), None)
        .unwrap();
    let alone = tracker
        .watch_file(&space.root.join("new.txt"), None)
        .unwrap();
    space.write("a.txt", "agent\n");
    space.write("sub/b.txt", "agent\n");
    space.write("new.txt", "agent\n");
    let db = rusqlite::Connection::open(space.file()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no BEFORE UPDATE ON ui_file_changes BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .unwrap();
    assert!(alone.finish().is_err());
    drop(cancelled);
    assert!(returned.finish().is_err());
    db.execute_batch("DROP TRIGGER no").unwrap();
    // what a command changes afterwards is the command's
    let command = tracker.begin_command(None).unwrap();
    space.write("sub/b.txt", "command\n");
    space.write("new.txt", "command\n");
    command.finish(false).unwrap();
    let mut log = log(&space, &tracker);
    log.sort();
    assert_eq!(
        log,
        [
            "a.txt file_tool a => agent",
            "new.txt command agent => command",
            "new.txt file_tool - => agent",
            "sub/b.txt command agent => command",
            "sub/b.txt file_tool b => agent",
        ]
    );
    // and no call is running
    tracker.clear_checkpoint_files(None).unwrap();
}

/// The journal can fail while a command's end is written, or while an earlier call's end that
/// waits is, before it.
#[test]
fn a_command_that_cannot_be_written_down_is_written_down_later() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let db = rusqlite::Connection::open(space.file()).unwrap();
    let refuse = |table: &str| {
        db.execute_batch(&format!(
            "CREATE TRIGGER no BEFORE UPDATE ON {table} BEGIN SELECT RAISE(ABORT, 'no'); END"
        ))
        .unwrap();
    };
    let allow = || db.execute_batch("DROP TRIGGER no").unwrap();

    let command = tracker.begin_command(None).unwrap();
    space.write("a.txt", "agent\n");
    refuse("ui_command_periods");
    assert!(command.finish(false).is_err());
    // what the user changes afterwards is nobody's
    space.write("sub/b.txt", "user\n");
    allow();
    tracker.command(|| space.write("new.txt", "command\n"));

    let cancelled = tracker
        .watch_file(&space.root.join("file.txt"), None)
        .unwrap();
    let command = tracker.begin_command(None).unwrap();
    space.write("file.txt", "agent\n");
    refuse("ui_file_changes");
    drop(cancelled);
    assert!(command.finish(false).is_err());
    allow();

    space.write("a.txt", "user\n");
    tracker.command(|| {});
    let mut log = log(&space, &tracker);
    log.sort();
    assert_eq!(
        log,
        [
            "a.txt command a => agent",
            "file.txt file_tool - => agent",
            "new.txt command - => command",
        ]
    );
    // and no call is running
    tracker.clear_checkpoint_files(None).unwrap();
}

/// Runs this test again in a process of its own, which `act`s and dies.
fn dies(test: &str, space: &Space, act: impl FnOnce(&Space)) -> bool {
    const ROOT: &str = "ISH_TEST_CHANGES_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        act(&Space {
            _dir: tempfile::tempdir().unwrap(),
            store: root.with_file_name("store"),
            root,
        });
        std::process::abort();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("changes::tests::record::{test}"),
            "--test-threads=1",
        ])
        .env(ROOT, &space.root)
        .output()
        .unwrap()
        .status;
    !status.success()
}

#[test]
fn a_process_that_dies_during_a_command() {
    let space = repo();
    assert!(dies(
        "a_process_that_dies_during_a_command",
        &space,
        |space| {
            let tracker = space.tracker("s");
            tracker.turn();
            tracker.command(|| space.write("done.txt", "done\n"));
            let _watch = tracker.begin_command(None).unwrap();
            space.write("a.txt", "agent\n");
            std::process::abort();
        }
    ));
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    let tracker = space.tracker("s");
    assert_eq!(
        log(&space, &tracker),
        ["done.txt command - => done", "a.txt interrupted a => agent"]
    );
    // the user may have written it since: not without being told
    assert_eq!(
        tracker.back(1, true),
        pairs(&[("a.txt", "leave"), ("done.txt", "leave")])
    );
    assert_eq!(
        tracker.back_named(&space, 1, &["a.txt"]),
        pairs(&[("a.txt", "restored")])
    );
}

#[test]
fn another_sessions_command_after_a_process_died_during_one() {
    let space = repo();
    assert!(dies(
        "another_sessions_command_after_a_process_died_during_one",
        &space,
        |space| {
            let tracker = space.tracker("s");
            tracker.turn();
            let _watch = tracker.begin_command(None).unwrap();
            space.write("a.txt", "agent\n");
            std::process::abort();
        }
    ));
    // it is not held up by a command of a process that is gone
    let other = space.tracker("other");
    other.turn();
    other.command(|| space.write("other.txt", "other\n"));
    assert_eq!(log(&space, &other), ["other.txt command - => other"]);
    // but it ran before the first session looked again, which cannot tell the two apart
    let tracker = space.tracker("s");
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt other_session a => agent",
            "other.txt other_session - => other"
        ]
    );
    assert_eq!(
        tracker.back(1, true),
        pairs(&[("a.txt", "conflict"), ("other.txt", "conflict")])
    );
}

#[test]
fn a_process_that_dies_during_file_calls_of_a_command() {
    let space = repo();
    assert!(dies(
        "a_process_that_dies_during_file_calls_of_a_command",
        &space,
        |space| {
            let tracker = space.tracker("s");
            tracker.turn();
            let _command = tracker.begin_command(None).unwrap();
            tracker.tool(space, "a.txt", "tool\n");
            space.write("made.txt", "command\n");
            let _tool = tracker
                .watch_file(&space.root.join("sub/b.txt"), None)
                .unwrap();
            space.write("sub/b.txt", "tool\n");
            std::process::abort();
        }
    ));
    let tracker = space.tracker("s");
    assert_eq!(
        log(&space, &tracker),
        [
            "a.txt file_tool a => tool",
            "sub/b.txt interrupted b => tool",
            "made.txt interrupted - => command",
        ]
    );
    assert_eq!(
        tracker.back(1, true),
        pairs(&[
            ("a.txt", "restored"),
            ("made.txt", "leave"),
            ("sub/b.txt", "leave")
        ])
    );
}

#[test]
fn a_background_job_whose_process_died_is_said() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.begin_command(None).unwrap().finish(true).unwrap();
    space.write("a.txt", "job or user\n");
    // the process ends, and with it what was known
    drop(tracker);
    let tracker = space.tracker("s");
    assert_eq!(log(&space, &tracker), [""; 0]);
    assert!(unknown(&tracker)[0].contains("background job"));
}

#[test]
fn a_process_that_dies_during_a_file_call() {
    let space = repo();
    assert!(dies(
        "a_process_that_dies_during_a_file_call",
        &space,
        |space| {
            let tracker = space.tracker("s");
            tracker.turn();
            let _one = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
            let _two = tracker
                .watch_file(&space.root.join("sub/b.txt"), None)
                .unwrap();
            space.write("a.txt", "agent\n");
            std::process::abort();
        }
    ));
    // a call of a process that is gone claims nothing
    let other = space.tracker("other");
    other.turn();
    other.command(|| space.write("sub/b.txt", "other\n"));
    assert_eq!(log(&space, &other), ["sub/b.txt command b => other"]);
    space.write("sub/b.txt", "b\n");
    let tracker = space.tracker("s");
    assert_eq!(log(&space, &tracker), ["a.txt interrupted a => agent"]);
}

#[test]
fn the_store_folder_inside_the_workspace_is_not_watched() {
    for mut space in [repo(), plain()] {
        space.store = space.root.join("state/ish");
        space.write("a.txt", "a\n");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| space.write("a.txt", "a2\n"));
        tracker.command(|| {});
        assert_eq!(log(&space, &tracker), ["a.txt command a => a2"]);
        assert_eq!(tracker.back(first, true).len(), 1);
    }
}

#[test]
fn a_repository_git_cannot_use() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    // the command breaks it: the files are still known, and compared one by one
    tracker.command(|| {
        std::fs::write(space.root.join(".git/HEAD"), "broken").unwrap();
        space.write("a.txt", "a2\n");
    });
    assert_eq!(log(&space, &tracker), ["a.txt command a => a2"]);
    // git's own files are never recorded
    tracker.tool(&space, ".git/HEAD", "ref: refs/heads/main\n");
    assert!(log(&space, &tracker)[1].starts_with(".git/HEAD file_tool uncopied"));
    assert!(!stored_anywhere(&space, b"refs/heads/main\n"));
}

#[test]
fn a_checkpoint_keeps_what_it_stands_before() {
    let space = plain();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    let prompt = vec![ContentPart::Text { text: "do".into() }];
    let second = tracker
        .begin_with(|new| {
            new.turn_id = Some("t2".into());
            new.history = (1, 4);
            new.undone = vec![(2, 3)];
            new.prompt.clone_from(&prompt);
        })
        .unwrap();
    drop(tracker);
    let tracker = space.tracker("s");
    let all = tracker.checkpoints().unwrap();
    assert_eq!(all[1].turn_id.as_deref(), Some("t2"));
    let row = &all[1].row;
    assert_eq!((row.before_sequence, row.history), (7, (1, 4)));
    assert_eq!(row.undone, [(2, 3)]);
    assert_eq!(tracker.prompt(second).unwrap(), prompt);
    assert_eq!(tracker.prompt(first).unwrap(), []);
}

#[test]
fn a_turn_that_did_not_start_leaves_no_checkpoint() {
    let space = plain();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "a\n");
    tracker.prepare_turn().unwrap();
    tracker.tool(&space, "b.txt", "b\n");
    assert_eq!(tracker.checkpoints().unwrap().len(), 1);
    assert_eq!(tracker.checkpoints().unwrap()[0].files, 2);
}

/// What a call does after its session closed is not recorded: its rows may be gone.
#[test]
fn nothing_is_recorded_once_a_session_closed() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let late = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    tracker.close().unwrap();
    space.write("a.txt", "late\n");
    assert!(late.finish().is_err());
    assert!(tracker.begin_command(None).is_err());
}

#[cfg(unix)]
#[test]
fn the_store_is_its_owners_alone() {
    use std::os::unix::fs::PermissionsExt;
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "a2\n");
    let mut todo = vec![space.store.clone()];
    while let Some(path) = todo.pop() {
        let found = std::fs::metadata(&path).unwrap();
        let mode = found.permissions().mode();
        assert_eq!(mode & 0o077, 0, "{}: {mode:o}", path.display());
        if found.is_dir() {
            todo.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
    }
}

/// Every file the record knows of is in the folder `root`.
fn all_within(tracker: &ChangeTracker, root: &Path) {
    let live = tracker.inner.lock().unwrap();
    let root = paths::stored(root).unwrap();
    for path in live.last.as_ref().unwrap().view.keys() {
        let below = paths::relative(path, &root);
        let below = below.unwrap_or_else(|| panic!("{}", paths::shown(path)));
        assert!(paths::plain(&paths::from_stored(below)), "{below:?}");
    }
}

/// A repository of its own with a file that no other folder's record is to see.
fn another() -> Space {
    let other = repo();
    other.write("other.txt", "not yours\n");
    other.write("sub/deep.txt", "not yours either\n");
    run(&other.root, &["add", "."]);
    run(&other.root, &["commit", "-q", "-m", "other"]);
    other
}

/// A command of the workspace changes a file of its own and one elsewhere: the first is
/// recorded, the second is neither listed nor copied.
fn only_its_own_are_recorded(space: &Space, outside: &Path) {
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "mine now\n");
        std::fs::write(outside, "not yours, changed\n").unwrap();
    });
    assert_eq!(log(space, &tracker), ["a.txt command a => mine now"]);
    assert!(unknown(&tracker).is_empty(), "{:?}", unknown(&tracker));
    all_within(&tracker, &space.root);
    assert!(stored_anywhere(space, b"mine now"));
    assert!(!stored_anywhere(space, b"not yours"));
}

/// `core.worktree` can name any folder. One that is neither the watched folder nor around it is
/// not listed: the folder is watched as one without git.
#[test]
fn a_work_tree_in_another_repository_is_not_listed() {
    for below in ["", "sub"] {
        let (space, other) = (repo(), another());
        let tree = other.root.join(below);
        run(
            &space.root,
            &["config", "core.worktree", tree.to_str().unwrap()],
        );
        only_its_own_are_recorded(&space, &other.root.join("sub/deep.txt"));
    }
}

/// A folder around the watched one is taken for the work tree only when git, asked there, still
/// reads the same repository.
#[test]
fn a_work_tree_around_the_folder_that_is_anothers_is_not_used() {
    for outer_is_a_repository in [true, false] {
        let mut space = plain();
        let outer = space.root.clone();
        space.root = outer.join("project");
        std::fs::create_dir(&space.root).unwrap();
        if outer_is_a_repository {
            run(&outer, &["init", "-q"]);
        }
        run(&space.root, &["init", "-q"]);
        run(
            &space.root,
            &["config", "core.worktree", outer.to_str().unwrap()],
        );
        space.write("a.txt", "a\n");
        std::fs::write(outer.join("beside.txt"), "not yours\n").unwrap();
        only_its_own_are_recorded(&space, &outer.join("beside.txt"));
    }
}

/// A repository inside the workspace whose work tree is elsewhere is said not to be watched.
#[test]
fn a_nested_repository_whose_work_tree_is_elsewhere_is_not_listed() {
    let (space, other) = (repo(), another());
    let nested = space.root.join("in");
    run(&space.root, &["init", "-q", "in"]);
    space.write("in/r.txt", "r\n");
    run(
        &nested,
        &["config", "core.worktree", other.root.to_str().unwrap()],
    );
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "mine now\n");
        other.write("other.txt", "not yours, changed\n");
    });
    assert_eq!(log(&space, &tracker), ["a.txt command a => mine now"]);
    all_within(&tracker, &space.root);
    assert!(!stored_anywhere(&space, b"not yours"));
    let said = tracker.unwatched();
    assert_eq!(said.len(), 1, "{said:?}");
}

/// An index that git did not write can name files above the top of its repository, and git lists
/// them. They are not looked at.
#[test]
fn an_index_that_names_a_file_outside_the_folder_is_not_followed() {
    for (watched, name) in [("", "../outside.txt"), ("sub", "sub/../../outside.txt")] {
        let mut space = repo();
        let top = space.root.clone();
        let outside = top.parent().unwrap().join("outside.txt");
        std::fs::write(&outside, "not yours\n").unwrap();
        // one entry, as git's index format has it: 40 bytes of what was last seen, the object,
        // the length of the name, the name, and the hash of it all (zeros: not checked)
        let mut index = b"DIRC\0\0\0\x02\0\0\0\x01".to_vec();
        let mut entry = vec![0; 40];
        entry[24..28].copy_from_slice(&0o100_644u32.to_be_bytes());
        entry.extend([1; 20]);
        entry.extend(u16::try_from(name.len()).unwrap().to_be_bytes());
        entry.extend(name.as_bytes());
        entry.resize((entry.len() / 8 + 1) * 8, 0);
        index.extend(entry);
        index.extend([0; 20]);
        std::fs::write(top.join(".git/index"), index).unwrap();
        assert!(run(&top, &["ls-files"]).contains("outside.txt"));
        space.root = top.join(watched);
        space.write("a.txt", "a\n");
        only_its_own_are_recorded(&space, &outside);
    }
}

/// A submodule and a linked working tree have a `.git` file and their repository elsewhere, a
/// submodule also a `core.worktree`: they are watched with git, as is a folder inside one.
#[test]
fn submodules_and_linked_working_trees_are_watched_with_git() {
    let (library, space) = (another(), repo());
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    let from = library.root.to_str().unwrap();
    run(&space.root, &[&add[..], &[from, "lib"]].concat());
    run(&space.root, &["commit", "-q", "-m", "library"]);
    let linked = space.root.parent().unwrap().join("linked");
    run(
        &space.root,
        &["worktree", "add", "-q", linked.to_str().unwrap()],
    );
    let top = space.root.clone();
    let module = top.join("lib");
    let watched = [
        (top, "lib/other.txt"),
        (module.clone(), "other.txt"),
        (module.join("sub"), "deep.txt"),
        (linked.clone(), "a.txt"),
        (linked.join("sub"), "b.txt"),
    ];
    for (at, (folder, name)) in watched.into_iter().enumerate() {
        let file = folder.join(name);
        let tracker = ChangeTracker::open(
            &space.sessions(&format!("s{at}")),
            &format!("s{at}"),
            std::slice::from_ref(&folder),
            Limits::default(),
        )
        .unwrap();
        tracker.turn();
        // ignored by the rules that git reads, so it is git that lists
        std::fs::write(folder.join("made.log"), "ignored\n").unwrap();
        tracker.command(|| {
            std::fs::write(folder.join("made.log"), "ignored still\n").unwrap();
            std::fs::write(&file, format!("changed {at}\n")).unwrap();
        });
        assert!(unknown(&tracker).is_empty(), "{folder:?}");
        assert!(tracker.unwatched().is_empty(), "{folder:?}");
        let live = tracker.inner.lock().unwrap();
        let changes = live.journal.changes(0).unwrap();
        let changed: Vec<_> = changes.iter().map(|change| change.path.clone()).collect();
        assert_eq!(changed, [paths::stored(&file).unwrap()], "{folder:?}");
    }
}

/// Folders that hold next to nothing have limits too: their number, and the time to list them.
#[test]
fn a_plain_folder_with_too_many_folders_is_said_and_not_walked_to_its_end() {
    for by_time in [false, true] {
        let space = plain();
        for at in 0..30 {
            std::fs::create_dir_all(space.root.join(format!("d{at:02}/e"))).unwrap();
        }
        space.write("a.txt", "a\n");
        let limits = Limits {
            plain_folders: if by_time { usize::MAX } else { 5 },
            scan_time: if by_time {
                std::time::Duration::ZERO
            } else {
                Limits::default().scan_time
            },
            ..Limits::default()
        };
        let tracker = space.tracker_with("s", limits);
        tracker.turn();
        let listed = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = listed.clone();
        hooks::set(Some(Box::new(move |step, _| {
            if step == "listing" {
                count.set(count.get() + 1);
            }
        })));
        tracker.command(|| space.write("a.txt", "a2\n"));
        hooks::set(None);
        // two listings, each given up early
        assert!(listed.get() <= 2 * 6, "{}", listed.get());
        assert_eq!(log(&space, &tracker), [""; 0]);
        let why = if by_time {
            "take more than 0 s to list"
        } else {
            "more than 5 folders"
        };
        let unknown = unknown(&tracker);
        assert!(unknown[0].contains(why), "{unknown:?}");
        assert_eq!(tracker.unwatched().len(), 1);
    }
}

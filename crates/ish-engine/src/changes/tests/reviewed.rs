//! One test for each finding of the review of this module.

use super::*;

fn with_commands() -> Selection {
    Selection {
        paths: None,
        include_command_changes: true,
    }
}

/// A folder without git that holds more than a few files is not watched. The user edits a file
/// while it is not; a command that makes the folder small enough again did not make that edit.
#[test]
fn an_edit_while_a_folder_was_not_watched_is_not_the_next_commands() {
    for (restarted, tool) in [(false, false), (true, false), (false, true)] {
        let case = format!("restarted={restarted} tool={tool}");
        let space = plain();
        space.write("src/a.c", "first\n");
        space.write("src/b.c", "first\n");
        let limits = Limits {
            plain_files: 5,
            ..Limits::default()
        };
        let tracker = space.tracker_with("s", limits);
        let checkpoint = tracker.turn();
        tracker.command(|| {
            for at in 0..9 {
                space.write(&format!("out/{at}.o"), "x");
            }
        });
        space.write("src/a.c", "user\n");
        let clean = tracker.begin_command(None).unwrap();
        if tool {
            tracker.tool(&space, "src/a.c", "user, then agent\n");
        }
        std::fs::remove_dir_all(space.root.join("out")).unwrap();
        let tracker = if restarted {
            // the process is gone before the command ended
            std::mem::forget(clean);
            space.tracker_with("s", limits)
        } else {
            clean.finish(false).unwrap();
            tracker
        };
        let left = space.read("src/a.c").unwrap();
        for selection in [
            with_commands(),
            Selection {
                paths: Some(vec![space.root.join("src/a.c")]),
                include_command_changes: true,
            },
        ] {
            tracker.restore(checkpoint, &selection).unwrap();
            assert_eq!(space.read("src/a.c").unwrap(), left, "{case}");
        }
        assert_eq!(space.read("src/b.c").unwrap(), "first\n", "{case}");
        // watched again: the next command's change is its own
        let next = tracker.turn();
        tracker.command(|| space.write("src/b.c", "command\n"));
        tracker.restore(next, &with_commands()).unwrap();
        assert_eq!(space.read("src/b.c").unwrap(), "first\n", "{case}");
    }
}

/// The same when git fails once: it lists nothing, and what was known of the folder is old then.
#[test]
fn an_edit_while_git_failed_is_not_the_next_commands() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| {});
    let index = std::fs::read(space.root.join(".git/index")).unwrap();
    space.write(".git/index", "not an index");
    space.write("a.txt", "user\n");
    tracker.command(|| space.write(".git/index", &index));
    tracker.restore(checkpoint, &with_commands()).unwrap();
    assert_eq!(space.read("a.txt").unwrap(), "user\n");
}

/// Ends a restore at `step` as a process that dies there does.
fn dies_at(tracker: ChangeTracker, checkpoint: i64, step: &'static str, name: &'static str) {
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        hooks::set(Some(Box::new(move |now, path| {
            assert!(now != step || !path.ends_with(name), "the process ends");
        })));
        let _ = tracker.restore(checkpoint, &with_commands());
    }));
    hooks::set(None);
    assert!(died.is_err());
}

fn leftovers(space: &Space) -> Vec<PathBuf> {
    let mut left: Vec<PathBuf> = everything(&space.root).into_keys().collect();
    left.retain(|path| path.to_string_lossy().contains(".ish-restore-"));
    left
}

/// The next session removes what a killed one kept: a file whose restore was cut short while
/// it had no name is given it back first.
#[test]
fn a_killed_sessions_restore_is_ended_before_its_data_goes() {
    for sweep in [true, false] {
        let space = plain();
        space.write("a.txt", "before\n");
        let tracker = space.tracker("killed");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "a.txt", "after\n");
        super::super::spot::hooks::WITHOUT_EXCHANGE.set(true);
        dies_at(tracker, checkpoint, "aside", "a.txt");
        super::super::spot::hooks::WITHOUT_EXCHANGE.set(false);
        assert_eq!(space.read("a.txt"), None);
        assert_eq!(leftovers(&space).len(), 2);
        if sweep {
            // opened again
            space.tracker("killed").recover().unwrap();
        }
        remove_session(&space, "killed").unwrap();
        assert_eq!(space.read("a.txt").unwrap(), "after\n");
        assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
        let left = std::fs::read_dir(space.copies()).unwrap();
        assert_eq!(left.count(), 0);
    }
}

/// In a repository that converts line endings, files that are stored as they are need no copy.
#[test]
fn files_git_holds_as_they_are_need_no_copy() {
    let space = many(250);
    space.write(".gitattributes", "* text=auto\n");
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "attributes"]);
    // Of files written a moment ago the last few would be read again after the command.
    later(5_000);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("many/0007.txt", "agent\n"));
    assert_eq!(tracker.files_bytes(), 7 + 6);
    tracker.back(checkpoint, true);
    assert_eq!(space.read("many/0007.txt").unwrap(), "file 7\n");
}

/// A scan copies for a limited time and a limited number of bytes. What it did not reach is
/// listed when it changes, never taken for changed otherwise, and copied before later commands.
#[test]
fn a_scan_has_a_limit_and_goes_on_later() {
    for by_time in [true, false] {
        let space = plain();
        for at in 0..10 {
            space.write(&format!("{at}.txt"), format!("file {at}\n"));
        }
        let limits = Limits {
            scan_time: if by_time {
                Duration::ZERO
            } else {
                Limits::default().scan_time
            },
            scan_bytes: if by_time { u64::MAX } else { 4 * 7 },
            ..Limits::default()
        };
        let tracker = space.tracker_with("s", limits);
        let first = tracker.turn();
        tracker.command(|| space.write("9.txt", "command\n"));
        // a command that changes nothing, a file call during one, and one on a file not reached
        tracker.command(|| {});
        let running = tracker.begin_command(None).unwrap();
        tracker.tool(&space, "8.txt", "tool\n");
        running.finish(false).unwrap();
        let changes = tracker.all_changes(None).unwrap();
        let names: Vec<_> = changes
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.mixed, file.changed_since))
            .collect();
        assert_eq!(names, [("8.txt", false, false), ("9.txt", false, false)]);
        assert_eq!(changes.files[0].certainty, Certainty::Certain);
        assert!(changes.files[1]
            .omitted
            .as_ref()
            .unwrap()
            .contains("too long"));
        let notices: Vec<_> = tracker.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].code, NoticeCode::CheckpointFilesPartial);
        assert_eq!(
            tracker.back(first, true),
            pairs(&[("8.txt", "restored"), ("9.txt", "unavailable")])
        );
        assert_eq!(space.read("9.txt").unwrap(), "command\n");
        if !by_time {
            // four files each time: the third command finds all of them copied
            for _ in 0..3 {
                tracker.inner.lock().unwrap().age_view();
                tracker.command(|| {});
            }
            let last = tracker.turn();
            tracker.command(|| space.write("7.txt", "command\n"));
            assert_eq!(tracker.back(last, true), pairs(&[("7.txt", "restored")]));
            assert_eq!(space.read("7.txt").unwrap(), "file 7\n");
        }
    }
}

/// A large file is copied piece by piece: byte for byte, and not at all when a key lies
/// across two pieces.
#[test]
fn a_large_file_is_copied_in_pieces() {
    const KEY: &str = "0123456789-a-known-key";
    let piece = super::super::objects::PIECE;
    let space = plain();
    let tracker = space.tracker("s");
    tracker.mask_with(ish_data_plane::redact::Redactor::new(vec![KEY.into()]));
    let bytes: Vec<u8> = (0..3 * piece + 17).map(|at| (at % 251) as u8).collect();
    let mut secret = vec![b'x'; 2 * piece];
    secret[piece - 5..piece - 5 + KEY.len()].copy_from_slice(KEY.as_bytes());
    space.write("large.bin", &bytes);
    space.write("secret.bin", &secret);
    let checkpoint = tracker.turn();
    tracker.tool(&space, "large.bin", "agent\n");
    tracker.tool(&space, "secret.bin", "agent\n");
    assert_eq!(
        tracker.back(checkpoint, false),
        pairs(&[("large.bin", "restored"), ("secret.bin", "unavailable")])
    );
    assert_eq!(std::fs::read(space.root.join("large.bin")).unwrap(), bytes);
    // nothing half-written, and nothing of the key
    let kept = everything(&space.store);
    assert!(kept.keys().all(|path| !path.ends_with(".part")));
    assert!(kept
        .values()
        .all(|bytes| !bytes.windows(KEY.len()).any(|part| part == KEY.as_bytes())));
}

/// A secret in a line of a diff, or in the target of a link, is masked, which is said; seeing
/// the diff does not make the file one that cannot be restored.
#[test]
fn a_secret_in_a_diff_is_masked() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.mask_with(ish_data_plane::redact::Redactor::new(Vec::new()));
    let checkpoint = tracker.turn();
    let secret = format!("ghp_{}", "a1".repeat(18));
    tracker.tool(&space, "a.txt", &format!("a\n{secret}\n"));
    tracker.tool(&space, "sub/b.txt", "plain\n");
    #[cfg(unix)]
    tracker.tool_with(&space, "link", || {
        std::os::unix::fs::symlink(&secret, space.root.join("link")).unwrap();
    });
    let changes = tracker.all_changes(None).unwrap();
    assert!(!changes.combined_diff().contains(&secret));
    for file in &changes.files {
        assert_eq!(file.masked, file.path != "sub/b.txt", "{file:?}");
        assert_eq!(file.omitted.is_some(), file.masked);
        if file.masked {
            assert!(file.diff.as_ref().unwrap().contains("[redacted]"));
            assert!(file.omitted.as_ref().unwrap().contains("cannot be applied"));
        }
    }
    let back = tracker.back(checkpoint, false);
    assert!(back
        .iter()
        .all(|(_, end)| end == "restored" || end == "removed"));
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
}

/// Names that hold credentials, and those that only look like them.
#[test]
fn names_that_say_credentials() {
    let holds =
        |name: &str| super::super::paths::holds_credentials(format!("/w/{name}").as_bytes());
    for name in [
        ".env",
        ".envrc",
        ".env.local",
        ".env_production",
        ".env-old",
        "prod.env",
        "id_rsa",
        "id_ed25519_sk",
        "id_work",
        "id_rsa.old",
        "id_ecdsa_sk",
        "id_ed25519-2024",
        "id_xmss",
        "ID_RSA",
    ] {
        assert!(holds(name), "{name}");
    }
    for name in [
        ".env.example",
        "prod.env.sample",
        "id_rsa.pub",
        "id_work.pub",
        "id_utils.py",
        "id_rsautils.py",
        "id_map.json",
        "environment",
        "grid_x",
    ] {
        assert!(!holds(name), "{name}");
    }
}

/// A link with such a name shows nothing and stays, even when it is named.
#[cfg(unix)]
#[test]
fn a_link_that_names_credentials_stays() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool_with(&space, ".env", || {
        std::os::unix::fs::symlink("somewhere", space.root.join(".env")).unwrap();
    });
    assert_eq!(tracker.all_changes(None).unwrap().files[0].diff, None);
    let back = tracker.back_named(&space, checkpoint, &[".env"]);
    assert_eq!(back, pairs(&[(".env", "unavailable")]));
    assert!(std::fs::symlink_metadata(space.root.join(".env")).is_ok());
}

/// The files went back and the last word could not be written: the same restore ends it.
#[test]
fn a_restore_whose_end_cannot_be_written_down_is_ended_later() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    let db = rusqlite::Connection::open(space.file()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER no BEFORE UPDATE ON ui_checkpoints BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .unwrap();
    assert!(tracker.restore(checkpoint, &with_commands()).is_err());
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
    // the same again has only the end to write
    db.execute_batch("DROP TRIGGER no").unwrap();
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert!(report.files.iter().all(|file| file.already));
    let rows = tracker.checkpoints().unwrap();
    assert_eq!(report.checkpoint, Some(rows[1].id));
    assert_eq!(tracker.back(rows[1].id, false).len(), 1);
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
}

/// Which rule decides when several apply, and what a range of changes counts as.
#[test]
fn the_first_rule_that_applies_decides() {
    let space = repo();
    for name in ["mixed", "command", "both", "goal", "differs", "tool"] {
        space.write(name, "before\n");
    }
    space.write("secret.pem", "before\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    for name in ["mixed", "both", "goal", "differs", "tool", "secret.pem"] {
        tracker.tool(&space, name, "tool\n");
    }
    tracker.command(|| {
        space.write("command", "command\n");
        space.write("both", "command\n");
    });
    space.write("mixed", "user\n");
    space.write("secret.pem", "user\n");
    tracker.command(|| space.write("mixed", "before\n"));
    tracker.tool(&space, "secret.pem", "tool\n");
    // as it was, or changed by the user: a command's change is left before that is looked at
    space.write("command", "user\n");
    space.write("goal", "before\n");
    space.write("differs", "user\n");
    let plan = |commands: bool| -> Vec<(String, String, Certainty)> {
        let selection = Selection {
            paths: None,
            include_command_changes: commands,
        };
        let plan = tracker.preview(checkpoint, &selection).unwrap();
        plan.files
            .into_iter()
            .map(|file| {
                let decision = serde_json::to_value(&file.decision).unwrap();
                let decision = decision["decision"].as_str().unwrap().to_string();
                (file.path, decision, file.certainty)
            })
            .collect()
    };
    let expected = |command: &str, both: &str| {
        let during = Certainty::DuringCommand;
        vec![
            ("both".to_string(), both.to_string(), during.clone()),
            ("command".into(), command.into(), during.clone()),
            ("differs".into(), "conflict".into(), Certainty::Certain),
            ("goal".into(), "restore".into(), Certainty::Certain),
            ("mixed".into(), "conflict".into(), during),
            (
                "secret.pem".into(),
                "unavailable".into(),
                Certainty::Certain,
            ),
            ("tool".into(), "restore".into(), Certainty::Certain),
        ]
    };
    assert_eq!(plan(false), expected("leave", "leave"));
    assert_eq!(plan(true), expected("conflict", "restore"));
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert_eq!(report.files[0].certainty, Certainty::DuringCommand);
    assert_eq!(report.files[6].certainty, Certainty::Certain);
}

/// The same restore again goes on under the checkpoint it had made, which undoes all of it.
#[test]
fn a_restore_cut_short_goes_on_under_its_checkpoint() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "sub/b.txt", "agent\n");
    dies_at(tracker, checkpoint, "noted", "b.txt");
    let tracker = space.tracker("s");
    assert!(tracker.clear_checkpoint_files(None).is_err());
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    let safety = tracker.checkpoints().unwrap()[1].id;
    assert_eq!(report.checkpoint, Some(safety));
    assert_eq!(tracker.checkpoints().unwrap().len(), 2);
    assert_eq!(space.read("sub/b.txt").unwrap(), "b\n");
    tracker.clear_checkpoint_files(Some(checkpoint)).unwrap();
    assert_eq!(
        tracker.back(safety, false),
        pairs(&[("a.txt", "restored"), ("sub/b.txt", "restored")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    assert_eq!(space.read("sub/b.txt").unwrap(), "agent\n");
}

/// Another restore, or a turn, gives it up: what it did not get to is said and left.
#[test]
fn another_restore_or_a_turn_gives_a_restore_cut_short_up() {
    for turn in [true, false] {
        let space = repo();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "a.txt", "agent\n");
        tracker.tool(&space, "sub/b.txt", "agent\n");
        let other = tracker.turn();
        dies_at(tracker, checkpoint, "noted", "b.txt");
        let tracker = space.tracker("s");
        if turn {
            tracker.turn();
        } else {
            let report = tracker.restore(other, &with_commands()).unwrap();
            let file = Path::new("sub").join("b.txt").display().to_string();
            let note = &report.notes[0];
            assert!(
                note.contains("interrupted") && note.contains(&file),
                "{note}"
            );
        }
        drop(tracker);
        let tracker = space.tracker("s");
        let row = &tracker.checkpoints().unwrap()[2];
        assert_eq!(row.incomplete, Vec::<String>::new());
        assert_eq!(row.interrupted.len(), 1);
        assert!(Path::new(&row.interrupted[0]).ends_with("sub/b.txt"));
        assert_eq!(space.read("sub/b.txt").unwrap(), "agent\n");
        // the restore asked for next is one of its own
        let report = tracker.restore(checkpoint, &with_commands()).unwrap();
        assert!(report.checkpoint.unwrap() > row.id);
        assert_eq!(space.read("sub/b.txt").unwrap(), "b\n");
    }
}

/// A process that ends while it clears copies leaves some no change names: they go when the
/// session is next opened, and those a change names stay.
#[test]
fn copies_nothing_names_go_when_the_session_is_opened() {
    let space = plain();
    space.write("a.txt", "first\n");
    space.write("unchanged.txt", "never changed\n");
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| space.write("a.txt", "second\n"));
    let second = tracker.turn();
    tracker.command(|| space.write("a.txt", "third\n"));
    // marked as cleared, and nothing removed yet
    tracker.writer()(&[CheckpointWrite::Cleared { through: first }]).unwrap();
    drop(tracker);
    let tracker = space.tracker("s");
    tracker.checkpoints().unwrap();
    assert_eq!(tracker.files_bytes(), 7 + 6);
    // the files are listed anew, and copied again
    let next = tracker.turn();
    tracker.command(|| space.write("unchanged.txt", "changed\n"));
    assert_eq!(
        tracker.back(next, true),
        pairs(&[("unchanged.txt", "restored")])
    );
    assert_eq!(tracker.back(second, true).len(), 2);
    assert_eq!(space.read("a.txt").unwrap(), "second\n");
}

/// That the copies take much space is said once, and once more after they were cleared.
#[test]
fn the_notice_of_large_copies_comes_again_after_a_clear() {
    let space = plain();
    let limits = Limits {
        warn_bytes: 1000,
        ..Limits::default()
    };
    let tracker = space.tracker_with("s", limits);
    for _ in 0..2 {
        tracker.turn();
        for at in 0..3 {
            tracker.tool(&space, "a.txt", &format!("{at}").repeat(600));
        }
        assert_eq!(tracker.take_notices().len(), 1);
        tracker.clear_checkpoint_files(None).unwrap();
        std::fs::remove_file(space.root.join("a.txt")).unwrap();
    }
}

/// One file has a filter, as with Git LFS: that file alone is read and copied, and the programs
/// the configuration names are not run. git itself would run them.
#[cfg(unix)]
#[test]
fn no_filter_is_run() {
    use std::os::unix::fs::PermissionsExt;
    for command in ["clean", "process"] {
        let space = many(250);
        // git compares a file with its object when it is as old as the index: with the filter
        let old = std::time::SystemTime::now() - Duration::from_secs(1000);
        let age = |path: &str| {
            let file = std::fs::File::options()
                .write(true)
                .open(space.root.join(path))
                .unwrap();
            file.set_modified(old).unwrap();
        };
        (0..250).for_each(|at| age(&format!("many/{at:04}.txt")));
        space.write(".gitattributes", "many/0003.txt filter=own.kind\n");
        run(&space.root, &["add", "."]);
        run(&space.root, &["update-index", "-q", "--refresh"]);
        let ran = space.store.with_file_name("ran");
        let script = space.store.with_file_name("script");
        let text = format!("#!/bin/sh\ntouch '{}'\ncat\n", ran.display());
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script.to_str().unwrap();
        // `git lfs install` configures filters for everyone, used or not
        for name in ["own.kind", "unused"] {
            let key = |last: &str| format!("filter.{name}.{last}");
            run(&space.root, &["config", &key(command), script]);
            run(&space.root, &["config", &key("required"), "true"]);
        }
        age(".git/index");
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.command(|| space.write("many/0007.txt", "agent\n"));
        // the file with the filter, and both sides of the one that changed
        assert_eq!(tracker.files_bytes(), 7 + 7 + 6);
        tracker.back(checkpoint, true);
        assert_eq!(space.read("many/0007.txt").unwrap(), "file 7\n");
        assert!(!ran.exists());

        age(".git/index");
        let _ = Command::new("git")
            .current_dir(&space.root)
            .args(["diff-files", "--name-only"])
            .output();
        assert!(ran.exists(), "git runs the {command} command");
    }
}

/// A local server's key may be a common word: files that hold it are kept like any other.
#[test]
fn a_short_key_makes_no_file_secret() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.mask_with(ish_data_plane::redact::Redactor::new(vec!["ollama".into()]));
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "uses ollama\n");
    assert_eq!(
        tracker.back(checkpoint, false),
        pairs(&[("a.txt", "restored")])
    );
}

/// The ignore file the user's configuration names changed: a file that is listed since was
/// there before.
#[test]
fn a_change_of_the_users_own_ignore_file_is_seen() {
    let space = repo();
    let excludes = space.store.with_file_name("excludes");
    std::fs::write(&excludes, "mine.dat\n").unwrap();
    let excludes_name = excludes.to_str().unwrap();
    run(&space.root, &["config", "core.excludesFile", excludes_name]);
    space.write("mine.dat", "user\n");
    later(40);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| std::fs::write(&excludes, "\n").unwrap());
    let back = tracker.back_named(&space, checkpoint, &["mine.dat"]);
    assert_eq!(back, pairs(&[("mine.dat", "leave")]));
    assert_eq!(space.read("mine.dat").unwrap(), "user\n");
}

/// A folder is replaced by a link at any moment of a restore: nothing behind the link is
/// written or removed. Windows does not let the folder go while a file of it is restored.
#[test]
fn a_folder_that_becomes_a_link_during_a_restore_leads_nowhere() {
    let mut reached = std::collections::BTreeSet::new();
    for exchange in [true, false] {
        for step in ["noted", "written", "moved", "aside", "exchanged"] {
            for (before, after) in [
                (Some("before\n"), Some("after\n")),
                (None, Some("after\n")),
                (Some("before\n"), None),
            ] {
                let case = format!("{step} {before:?} {after:?} exchange={exchange}");
                let space = plain();
                space.write("sub/keep.txt", "keep\n");
                if let Some(text) = before {
                    space.write("sub/f.txt", text);
                }
                let elsewhere = space.root.with_file_name("elsewhere");
                std::fs::create_dir(&elsewhere).unwrap();
                if let Some(text) = after {
                    // what is there looks like the session's file
                    std::fs::write(elsewhere.join("f.txt"), text).unwrap();
                }
                let tracker = space.tracker("s");
                let checkpoint = tracker.turn();
                tracker.tool_with(&space, "sub/f.txt", || match after {
                    Some(text) => space.write("sub/f.txt", text),
                    None => std::fs::remove_file(space.root.join("sub/f.txt")).unwrap(),
                });
                let outside = everything(&elsewhere);
                let (sub, target) = (space.root.join("sub"), elsewhere.clone());
                let ran = std::rc::Rc::new(std::cell::Cell::new(false));
                let mark = ran.clone();
                hooks::set(Some(Box::new(move |now, _| {
                    if now == step && !mark.replace(true) {
                        let moved = std::fs::rename(&sub, sub.with_file_name("moved"));
                        assert_eq!(moved.is_ok(), cfg!(unix), "{moved:?}");
                        if moved.is_ok() {
                            link_folder(&target, &sub);
                        }
                    }
                })));
                super::super::spot::hooks::WITHOUT_EXCHANGE.set(!exchange);
                let report = tracker.restore(checkpoint, &with_commands()).unwrap();
                super::super::spot::hooks::WITHOUT_EXCHANGE.set(false);
                hooks::set(None);
                if ran.get() {
                    let way = match (before, after) {
                        (Some(_), Some(_)) => "rewrite",
                        (None, _) => "remove",
                        (_, None) => "recreate",
                    };
                    reached.insert((exchange, step, way));
                }
                assert_eq!(everything(&elsewhere), outside, "{case}: {report:?}");
                assert_eq!(leftovers(&space), Vec::<PathBuf>::new(), "{case}");
                if cfg!(windows) {
                    assert_eq!(space.read("sub/f.txt").as_deref(), before, "{case}");
                } else if ran.get() {
                    let there = space.read("moved/f.txt");
                    let either = [before, after].contains(&there.as_deref());
                    assert!(either, "{case}: {there:?}");
                    if matches!(step, "noted" | "written") {
                        // nothing had happened to the file yet: it stays, and that is said
                        assert_eq!(there.as_deref(), after, "{case}");
                        assert!(report.files[0].outcome != Outcome::Restored, "{case}");
                        assert!(report.files[0].outcome != Outcome::Removed, "{case}");
                    }
                }
            }
        }
    }
    // each step each way of going back takes: none may drop out
    let without = [
        ("aside", "remove"),
        ("aside", "rewrite"),
        ("moved", "remove"),
        ("moved", "rewrite"),
        ("noted", "recreate"),
        ("noted", "remove"),
        ("noted", "rewrite"),
        ("written", "recreate"),
        ("written", "rewrite"),
    ];
    let with = [
        ("aside", "remove"),
        ("exchanged", "rewrite"),
        ("moved", "remove"),
        ("noted", "recreate"),
        ("noted", "remove"),
        ("noted", "rewrite"),
        ("written", "recreate"),
        ("written", "rewrite"),
    ];
    for exchange in [true, false] {
        let steps = reached.iter().filter(|(with, ..)| *with == exchange);
        let steps: Vec<_> = steps.map(|(_, step, way)| (*step, *way)).collect();
        // Windows has no exchange
        let all = if exchange && cfg!(unix) {
            &with[..]
        } else {
            &without[..]
        };
        assert_eq!(steps, all, "exchange={exchange}");
    }
}

/// A cancelled file call is dropped where nothing may block: the file is read elsewhere.
#[test]
fn a_cancelled_call_reads_nothing_where_it_is_dropped() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let watch = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    space.write("a.txt", "agent\n");
    hooks::set(Some(Box::new(|step, _| assert_ne!(step, "read"))));
    drop(watch);
    hooks::set(None);
    let changes = tracker.all_changes(None).unwrap();
    assert_eq!(changes.files[0].certainty, Certainty::Certain);
}

/// A restore that changed no file after all is one all the same: its checkpoint was written, and
/// is named.
#[test]
fn a_restore_that_comes_too_late_has_its_checkpoint() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    // saved at the last moment
    let path = space.root.join("a.txt");
    hooks::set(Some(Box::new(move |step, _| {
        if step == "written" {
            std::fs::write(&path, "user\n").unwrap();
        }
    })));
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    hooks::set(None);
    assert_eq!(outcomes(&report), pairs(&[("a.txt", "conflict")]));
    assert_eq!(report.checkpoint, Some(checkpoint + 1));
    let rows = tracker.checkpoints().unwrap();
    assert_eq!((rows.len(), rows[1].files), (2, 0));
    assert!(rows[1].incomplete.is_empty());
}

/// The index calls a folder `Sub`, the disk `sub`: its file has one path.
#[cfg(unix)]
#[test]
fn a_folder_the_index_spells_in_another_case_has_one_path() {
    let space = repo();
    let listing = run(&space.root, &["ls-files", "-s", "sub/b.txt"]);
    let id = listing.split(' ').nth(1).unwrap();
    let entry = format!("100644,{id},Sub/b.txt");
    run(&space.root, &["rm", "-q", "--cached", "sub/b.txt"]);
    run(
        &space.root,
        &["update-index", "--add", "--cacheinfo", &entry],
    );
    // what a file system that ignores case answers; where the disk is one, it answers itself
    let other = space.root.join("Sub");
    if !other.exists() {
        std::os::unix::fs::symlink("sub", &other).unwrap();
        super::super::paths::SPELLING.with_borrow_mut(|spelling| {
            spelling.insert(other, space.root.join("sub"));
        });
    }
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("sub/b.txt", "command\n"));
    let named = |changes: SessionChanges| -> Vec<String> {
        changes.files.into_iter().map(|file| file.path).collect()
    };
    assert_eq!(named(tracker.all_changes(None).unwrap()), ["sub/b.txt"]);
    let count = {
        let live = tracker.inner.lock().unwrap();
        live.paths_like(b"/sub/b.txt")
    };
    assert_eq!(count, 1);
    tracker.back(checkpoint, true);
    assert_eq!(space.read("sub/b.txt").unwrap(), "b\n");
}

/// Where the file system can neither exchange files nor give one a second name, a restore
/// says so and leaves the file.
#[cfg(unix)]
#[test]
fn a_file_system_without_safe_renames_is_said() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "new.txt", "agent\n");
    super::super::spot::hooks::WITHOUT_SAFE_RENAME.set(true);
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    super::super::spot::hooks::WITHOUT_SAFE_RENAME.set(false);
    for file in &report.files {
        let Outcome::NotRestored {
            why: Decision::Unavailable { reason },
        } = &file.outcome
        else {
            panic!("{file:?}");
        };
        assert!(reason.contains("the file system"), "{reason}");
        assert_eq!(reason.word, RecordReason::Permission);
    }
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
}

/// What is not recorded is listed with the files: one entry for each folder in which git ignores
/// files, and one for each that is not watched. It is still known after a restart.
#[test]
fn folders_with_changes_that_are_not_recorded_are_listed() {
    let space = plain();
    space.write("loose/x.txt", "x\n");
    space.write("node_modules/y.js", "y\n");
    run(&space.root, &["init", "-q", "one"]);
    let tracker = space.tracker("s");
    tracker.turn();
    assert_eq!(tracker.all_changes(None).unwrap().not_recorded, []);
    tracker.command(|| {});
    drop(tracker);
    let tracker = space.tracker("s");
    let listed = tracker.all_changes(None).unwrap().not_recorded;
    let names: Vec<_> = listed
        .iter()
        .map(|(path, why)| {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            (name, why.contains("ignores"))
        })
        .collect();
    assert_eq!(names, [("node_modules", false), ("one", true)]);
}

/// A fork lists the checkpoints it was made from, which restore the conversation and no file.
#[test]
fn a_fork_starts_without_file_checkpoints() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.begin_with(|new| new.history = (0, 3)).unwrap();
    tracker.tool(&space, "a.txt", "agent\n");
    let second = tracker.turn();
    space
        .sessions("fork")
        .write(false, |conn| {
            super::super::journal::fork_rows(conn, "s", "fork", first, None)
        })
        .unwrap();
    drop(tracker);
    remove_session(&space, "s").unwrap();

    let fork = space.tracker("fork");
    let rows = fork.checkpoints().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].unavailable, Some(RecordReason::Forked));
    assert_eq!(rows[0].row.history, (0, 3));
    assert_eq!(fork.turn(), second);
    fork.tool(&space, "a.txt", "fork\n");
    assert_eq!(fork.back(first, true), pairs(&[("a.txt", "unavailable")]));
    assert_eq!(fork.back(second, true), pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
}

/// A file made during a command is left when command changes are asked for, which is said, and
/// removed when it is named.
#[test]
fn a_file_new_since_a_command_is_removed_only_when_it_is_named() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("made.txt", "command\n"));
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("made.txt", "leave")]));
    assert_eq!(report.files[0].certainty, Certainty::DuringCommand);
    assert!(space.read("made.txt").is_some());
    let back = tracker.back_named(&space, checkpoint, &["made.txt"]);
    assert_eq!(back, pairs(&[("made.txt", "removed")]));
    assert_eq!(space.read("made.txt"), None);
}

/// Before a file is renamed, its copy, the row and the new file are on the disk: one full flush
/// for each drive, after the last write.
#[cfg(unix)]
#[test]
fn everything_is_on_the_disk_before_a_file_is_renamed() {
    let full = |events: &[(&str, PathBuf)]| -> usize {
        events.iter().filter(|(what, _)| *what == "full").count()
    };
    for (exchange, elsewhere) in [(true, false), (false, false), (true, true), (false, true)] {
        for way in ["rewrite", "recreate", "remove", "link"] {
            let case = format!("{way} exchange={exchange} elsewhere={elsewhere}");
            let space = plain();
            let path = space.root.join("f");
            match way {
                "remove" => {}
                "link" => std::os::unix::fs::symlink("target", &path).unwrap(),
                _ => space.write("f", "before\n"),
            }
            let tracker = space.tracker("s");
            let checkpoint = tracker.turn();
            tracker.tool_with(&space, "f", || {
                if way != "remove" {
                    std::fs::remove_file(&path).unwrap();
                }
                if way != "recreate" {
                    space.write("f", "after\n");
                }
            });
            super::super::spot::hooks::WITHOUT_EXCHANGE.set(!exchange);
            hooks::STORE_ELSEWHERE.set(elsewhere);
            hooks::EVENTS.take();
            let report = tracker.restore(checkpoint, &with_commands()).unwrap();
            let events = hooks::EVENTS.take();
            super::super::spot::hooks::WITHOUT_EXCHANGE.set(false);
            hooks::STORE_ELSEWHERE.set(false);
            assert_eq!(
                outcomes(&report)[0].1,
                if way == "remove" {
                    "removed"
                } else {
                    "restored"
                }
            );

            let renamed = events.iter().position(|(what, _)| *what == "rename");
            let (before, after) = events.split_at(renamed.expect("a rename"));
            let last = before
                .iter()
                .rposition(|(what, _)| *what != "full")
                .unwrap();
            let flushed = &before[last + 1..];
            let at = |folder: &Path| flushed.iter().any(|(_, path)| path.starts_with(folder));
            assert!(!flushed.is_empty(), "{case}: {events:?}");
            if elsewhere || way == "remove" {
                assert!(at(&space.store), "{case}: {events:?}");
            }
            if way != "remove" {
                assert!(at(&space.root), "{case}: {events:?}");
            }
            assert_eq!(flushed.len(), full(before), "{case}: {events:?}");
            assert_eq!(flushed.len(), 1 + usize::from(elsewhere && way != "remove"));
            // the copy was handed to the drive before the row that says it is there
            let row = before.iter().position(|(what, _)| *what == "row").unwrap();
            if way != "recreate" {
                let copies = before[..row].iter().filter(|(what, _)| *what == "fsync");
                assert_eq!(copies.count(), 3, "{case}: {events:?}");
            }
            // at the end the names, then each drive once
            let names = after
                .iter()
                .rposition(|(what, path)| *what == "fsync" && *path == space.root);
            assert_eq!(
                full(&after[names.unwrap()..]),
                1 + usize::from(elsewhere),
                "{case}"
            );
            assert_eq!(
                full(after),
                1 + usize::from(elsewhere),
                "{case}: {events:?}"
            );
        }
    }
}

#[test]
fn ten_files_take_ten_full_flushes_and_one() {
    let space = plain();
    for at in 0..10 {
        space.write(&format!("{}/{at}.txt", at % 3), "before\n");
    }
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| {
        for at in 0..10 {
            space.write(&format!("{}/{at}.txt", at % 3), format!("after {at}\n"));
        }
    });
    hooks::EVENTS.take();
    assert_eq!(tracker.back(checkpoint, true).len(), 10);
    let events = hooks::EVENTS.take();
    let full = events.iter().filter(|(what, _)| *what == "full").count();
    // Windows has none for a folder
    assert_eq!(full, 10 + usize::from(cfg!(unix)), "{events:?}");
}

/// git is asked for the user's ignore file once, and again when its configuration changed.
#[test]
fn the_name_of_the_ignore_file_is_asked_for_once() {
    let space = repo();
    let repository = super::super::git::repository(&space.root).unwrap();
    let config = space.root.join(".git/config");
    let ask = || super::super::git::excludes_file(&repository, vec![config.clone()]);
    let asked = || {
        let asked = super::super::git::ASKED.lock();
        asked.iter().filter(|top| **top == repository.top).count()
    };
    // written a moment ago: not to be relied on
    ask();
    ask();
    assert_eq!(asked(), 2);
    later(5000);
    let first = ask();
    assert_eq!((ask(), asked()), (first, 3));
    run(&space.root, &["config", "core.excludesFile", "mine"]);
    assert_eq!(ask(), Some(space.root.join("mine")));
    assert_eq!((ask().is_some(), asked()), (true, 4));
    // an included file counts, also one that is not there yet or whose condition does not hold
    run(&space.root, &["config", "include.path", "more"]);
    let elsewhere = "includeIf.gitdir:/elsewhere/.path";
    // Windows may have no HOME, and git finds one by itself then
    let there = if cfg!(windows) {
        "not-there"
    } else {
        "~/not-there"
    };
    run(&space.root, &["config", elsewhere, there]);
    ask();
    assert_eq!((ask().is_some(), asked()), (true, 5));
    std::fs::write(
        space.root.join(".git/more"),
        "[core]\nexcludesFile = other\n",
    )
    .unwrap();
    assert_eq!(ask(), Some(space.root.join("other")));
    assert_eq!((ask().is_some(), asked()), (true, 6));
    // one that counts on some branches comes to count without a change of any file named here
    let branch = "includeIf.onbranch:topic.path";
    run(&space.root, &["config", branch, "topic"]);
    std::fs::write(
        space.root.join(".git/topic"),
        "[core]\nexcludesFile = topic\n",
    )
    .unwrap();
    assert_eq!(ask(), Some(space.root.join("other")));
    run(&space.root, &["checkout", "-q", "-b", "topic"]);
    assert_eq!(ask(), Some(space.root.join("topic")));
}

/// Each filter is switched off once, however many keys it has.
#[test]
fn a_filter_is_named_once_on_the_command_line() {
    let space = repo();
    for key in ["clean", "smudge", "process", "required"] {
        run(
            &space.root,
            &["config", &format!("filter.own.{key}"), "true"],
        );
    }
    let repository = super::super::git::repository(&space.root).unwrap();
    let set = super::super::git::without_filters(&repository).unwrap();
    let own = set.iter().filter(|set| set.starts_with("filter.own."));
    assert_eq!(own.count(), 3, "{set:?}");
}

/// A repository whose files git does not list in time is not watched, which is said: what the
/// command changed there is no change of the session, and stays.
#[cfg(unix)]
#[test]
fn a_repository_git_does_not_list_in_time_is_said() {
    use std::os::unix::ffi::OsStrExt;
    let space = repo();
    // git waits for someone to write into it
    let pipe = space.root.join("sub/.gitignore");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated name that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    hooks::GIT_LIMIT.set(Some(Duration::from_secs(1)));
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("a.txt", "command\n"));
    // the file tools need no listing
    tracker.tool(&space, "sub/b.txt", "agent\n");
    hooks::GIT_LIMIT.set(None);
    let folder = space.root.display().to_string();
    let why = Why::known(
        RecordReason::TooSlow,
        "git ls-files did not answer within 1 s",
    );
    assert_eq!(
        tracker.unwatched(),
        [(folder.clone().into_bytes(), why.clone())]
    );
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("sub/b.txt", "restored")]));
    let said = format!("what commands changed in {folder} is not recorded: {why}");
    assert!(report.notes.contains(&said), "{:?}", report.notes);
    assert_eq!(space.read("a.txt").unwrap(), "command\n");
}

/// Nor is git waited for without end when it stands still inside an object.
#[cfg(unix)]
#[test]
fn an_object_git_does_not_read_in_time_is_not_waited_for() {
    use std::os::unix::ffi::OsStrExt;
    let space = repo();
    let id = |name: &str| {
        let id = run(&space.root, &["rev-parse", &format!("HEAD:{name}")]);
        id.trim().to_string()
    };
    let ids = [id("a.txt"), id("sub/b.txt")];
    // git waits for someone to write into it
    let pipe = (space.root.join(".git/objects"))
        .join(&ids[1][..2])
        .join(&ids[1][2..]);
    std::fs::remove_file(&pipe).unwrap();
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated name that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let mut read = Vec::new();
    let done = git::each_blob_within(Duration::from_secs(2), &space.root, &ids, |at, bytes| {
        read.push((at, bytes));
    });
    assert_eq!(done.unwrap_err().word, RecordReason::TooSlow);
    assert_eq!(read, [(0, Some(b"a\n".to_vec()))]);
}

/// Every file was back when the process ended, and only that was not written down: the next turn
/// closes that restore.
#[test]
fn a_turn_closes_a_restore_whose_end_was_not_written_down() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    dies_at(tracker, checkpoint, "decided", "");
    let tracker = space.tracker("s");
    let restoring = || {
        let live = tracker.inner.lock().unwrap();
        let rows = live.journal.checkpoints().unwrap();
        rows.iter()
            .filter(|row| {
                let mark = row.restore.as_ref();
                mark.is_some_and(|mark| !mark.files.is_empty())
            })
            .count()
    };
    assert_eq!(restoring(), 1);
    tracker.turn();
    assert_eq!(restoring(), 0);
    let interrupted = |row: &Checkpoint| row.interrupted.len();
    let rows = tracker.checkpoints().unwrap();
    assert_eq!(rows.iter().map(interrupted).sum::<usize>(), 0);
}

/// While the look at what a cancelled call left is waited for, another call can be cancelled.
#[test]
fn a_look_that_takes_long_holds_up_no_cancelled_call() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    let watch = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    space.write("a.txt", "agent\n");
    drop(watch);
    let (tell, found) = std::sync::mpsc::channel();
    let real = {
        let mut cancelled = tracker.inner.cancelled.lock();
        std::mem::replace(&mut cancelled[0].found, found)
    };
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| tracker.all_changes(None).unwrap().files.len());
        let long = Duration::from_secs(20);
        loop {
            // it is waited for: the list was taken and is free
            let cancelled = tracker.inner.cancelled.try_lock_for(long);
            if cancelled.is_none_or(|list| list.is_empty()) {
                break;
            }
            std::thread::yield_now();
        }
        let free = tracker.inner.cancelled.try_lock_for(long).is_some();
        tell.send(real.recv().unwrap()).unwrap();
        assert!(free);
        assert_eq!(waiting.join().unwrap(), 1);
    });
}

/// A call that is still copying when its session is removed leaves nothing behind.
#[test]
fn nothing_is_copied_for_a_session_that_was_removed() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    remove_session(&space, "s").unwrap();
    let objects = &tracker.inner.objects;
    assert!(objects.put(&"ab".repeat(32), b"late", false).is_err());
    assert_eq!(std::fs::read_dir(space.copies()).unwrap().count(), 0);
    // one of the same name is another session
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "again\n");
    assert_eq!(
        tracker.back(checkpoint, false),
        pairs(&[("a.txt", "restored")])
    );
}

/// The process ended when every file was back and only the end was not written down: the same
/// restore again has nothing to do, and names the checkpoint that undoes it.
#[test]
fn a_restore_repeated_with_nothing_left_names_its_checkpoint() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "sub/b.txt", "agent\n");
    dies_at(tracker, checkpoint, "decided", "");
    let tracker = space.tracker("s");
    let safety = tracker.checkpoints().unwrap()[1].id;
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert!(report.files.iter().all(|file| file.already));
    assert_eq!(report.checkpoint, Some(safety));
    assert_eq!(tracker.back(safety, false).len(), 2);
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");

    // what the session does after such a restore is not put into its checkpoint
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "more\n");
    dies_at(tracker, checkpoint, "decided", "");
    let tracker = space.tracker("s");
    tracker.tool(&space, "a.txt", "even more\n");
    let first = tracker.checkpoints().unwrap().last().unwrap().id;
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    let second = report.checkpoint.unwrap();
    assert!(second > first);
    tracker.back(second, false);
    assert_eq!(space.read("a.txt").unwrap(), "even more\n");
    space.write("a.txt", "agent\n");

    // it had not come to any file, and the user brought them back
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "more\n");
    dies_at(tracker, checkpoint, "noted", "a.txt");
    let tracker = space.tracker("s");
    let rows = tracker.checkpoints().unwrap().len();
    space.write("a.txt", "agent\n");
    let report = tracker.restore(checkpoint, &with_commands()).unwrap();
    assert!(report.files.iter().all(|file| file.already));
    let now = tracker.checkpoints().unwrap();
    assert_eq!(now.len(), rows);
    assert_eq!(report.checkpoint, Some(now[rows - 1].id));
}

/// A file is to be read again, since it was written just before it was read, and the time of the
/// scan is used up by others: what is found later is not taken for the command's.
#[test]
fn a_file_there_was_no_time_to_read_again_is_not_the_commands() {
    let space = plain();
    space.write("z.txt", "before\n");
    let limits = Limits {
        scan_bytes: 14,
        ..Limits::default()
    };
    let tracker = space.tracker_with("s", limits);
    let checkpoint = tracker.turn();
    tracker.command(|| {});
    // the user's, in the same tick as the read: it looks as it did
    space.write("z.txt", "user..\n");
    let path = space.root.join("z.txt");
    let (_, seen) = super::super::scan::look(
        &path,
        &limits,
        &tracker.inner.objects,
        super::super::scan::Keep::No,
    );
    let entry = |change: &dyn Fn(&mut super::super::scan::Entry), name: &str| {
        let mut live = tracker.inner.lock().unwrap();
        let path = super::super::paths::stored(&space.root.join(name)).unwrap();
        change(live.last.as_mut().unwrap().view.get_mut(&path).unwrap());
    };
    entry(
        &|entry| {
            entry.seen = seen;
            entry.again = true;
        },
        "z.txt",
    );
    space.write("0.txt", "fourteen byte\n");
    let running = tracker.begin_command(None).unwrap();
    entry(&|entry| entry.again = false, "0.txt");
    running.finish(false).unwrap();
    let changes = tracker.all_changes(None).unwrap();
    assert_eq!(changes.files.len(), 1);
    assert!(matches!(
        changes.files[0].certainty,
        Certainty::Unclear { .. }
    ));
    assert_eq!(tracker.back(checkpoint, true), pairs(&[("z.txt", "leave")]));
    assert_eq!(space.read("z.txt").unwrap(), "user..\n");
}

/// git gets the time its scan has left, and never less than ten seconds.
#[test]
fn git_gets_the_rest_of_the_scans_time() {
    use super::super::git::limit;
    let seconds = Duration::from_secs;
    let now = std::time::Instant::now();
    assert_eq!(limit(None), seconds(10));
    assert_eq!(limit(Some(now)), seconds(10));
    let long = limit(Some(now + seconds(40)));
    assert!(long > seconds(30) && long <= seconds(40), "{long:?}");
}

/// A folder above the file that lets no one list it can be passed all the same.
#[cfg(unix)]
#[test]
fn a_folder_that_may_not_be_listed_leads_further() {
    use std::os::unix::fs::PermissionsExt;
    let space = plain();
    space.write("closed/in/f.txt", "before\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "closed/in/f.txt", "agent\n");
    let closed = space.root.join("closed");
    let mode = |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode));
    mode(0o311).unwrap();
    let back = tracker.back(checkpoint, false);
    mode(0o755).unwrap();
    assert_eq!(back, pairs(&[("closed/in/f.txt", "restored")]));
}

/// The process ended during a restore, and the folder is gone since: the path is said, with the
/// name the file may have in the folder.
#[test]
fn a_restore_cut_short_in_a_folder_that_is_gone_is_said() {
    for sweep in [true, false] {
        let space = plain();
        space.write("sub/a.txt", "before\n");
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "sub/a.txt", "agent\n");
        super::super::spot::hooks::WITHOUT_EXCHANGE.set(true);
        dies_at(tracker, checkpoint, "aside", "a.txt");
        super::super::spot::hooks::WITHOUT_EXCHANGE.set(false);
        std::fs::rename(space.root.join("sub"), space.root.join("moved")).unwrap();
        let notes = if sweep {
            remove_session(&space, "s").unwrap()
        } else {
            let tracker = space.tracker("s");
            tracker.checkpoints().unwrap();
            let notices = tracker.take_notices();
            assert_eq!(notices[0].code, NoticeCode::RestoreCutShort);
            notices.into_iter().map(|notice| notice.message).collect()
        };
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("sub/a.txt") || notes[0].contains("sub\\a.txt"));
        let left = leftovers(&space);
        let old = left.iter().find(|path| path.extension().unwrap() == "old");
        let name = old.unwrap().file_name().unwrap().to_str().unwrap();
        assert!(notes[0].contains(name), "{notes:?}");
    }
}

/// A session that cannot be recovered is not removed until it can be.
#[test]
fn a_session_that_cannot_be_recovered_stays() {
    let space = plain();
    space.write("sub/a.txt", "before\n");
    let tracker = space.tracker("killed");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "sub/a.txt", "agent\n");
    super::super::spot::hooks::WITHOUT_EXCHANGE.set(true);
    dies_at(tracker, checkpoint, "aside", "a.txt");
    super::super::spot::hooks::WITHOUT_EXCHANGE.set(false);
    let (sub, moved) = (space.root.join("sub"), space.root.join("moved"));
    std::fs::rename(&sub, &moved).unwrap();
    link_folder(&moved, &sub);
    let remove = || remove_session(&space, "killed");
    for _ in 0..2 {
        let why = remove().unwrap_err();
        assert!(why.contains("a.txt"), "{why}");
        assert!(space.copies().join("killed").is_dir());
    }
    #[cfg(unix)]
    std::fs::remove_file(&sub).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&sub).unwrap();
    std::fs::rename(&moved, &sub).unwrap();
    assert_eq!(remove().unwrap(), [""; 0]);
    assert_eq!(space.read("sub/a.txt").unwrap(), "agent\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
}

/// No folder is opened, or made, through a link, and no file takes the place of another.
#[test]
fn a_folder_is_not_opened_through_a_link() {
    use super::super::spot::Folder;
    let space = plain();
    let outside = space.root.with_file_name("outside");
    std::fs::create_dir(&outside).unwrap();
    let link = space.root.join("link");
    link_folder(&outside, &link);
    assert!(Folder::open(&link).is_err());
    assert!(Folder::make(&link).is_err());
    assert!(Folder::make(&link.join("new/deep")).is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    let made = space.root.join("made/deep");
    let folder = Folder::make(&made).unwrap();
    space.write("made/deep/one", "one");
    space.write("made/deep/two", "two");
    let (one, two) = (made.join("one"), made.join("two"));
    assert!(folder.spot(&one).rename_new(&folder.spot(&two)).is_err());
    assert_eq!(space.read("made/deep/one").unwrap(), "one");
    assert_eq!(space.read("made/deep/two").unwrap(), "two");
    assert!(folder.spot(&two).create().is_err());
    folder
        .spot(&one)
        .rename_new(&folder.spot(&made.join("three")))
        .unwrap();
    assert_eq!(space.read("made/deep/three").unwrap(), "one");
}

/// A file is no folder, and what is below it is not merely missing: a restore that was cut short
/// must not take it for gone.
#[test]
fn a_file_is_not_opened_as_a_folder() {
    use super::super::spot::Folder;
    let space = plain();
    space.write("file", "text");
    let kind = |path: &str| Folder::open(&space.root.join(path)).err().unwrap().kind();
    assert_eq!(kind("file"), std::io::ErrorKind::NotADirectory);
    assert_eq!(kind("file/below"), std::io::ErrorKind::NotADirectory);
    assert_eq!(kind("file/below/deep"), std::io::ErrorKind::NotADirectory);
    assert_eq!(kind("gone/below"), std::io::ErrorKind::NotFound);
}

/// What only Windows has: a read-only file goes back read-only, with who may read it, and one a
/// program holds open stays as it is.
#[cfg(windows)]
#[test]
fn what_windows_keeps_on_a_file_goes_back() {
    use std::os::windows::fs::OpenOptionsExt;
    let space = plain();
    let readonly = |name: &str, on: bool| {
        let path = space.root.join(name);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(on);
        std::fs::set_permissions(&path, permissions).unwrap();
    };
    let access = |name: &str| {
        let out = Command::new("icacls").arg(space.root.join(name)).output();
        String::from_utf8_lossy(&out.unwrap().stdout).into_owned()
    };
    for name in ["held.txt", "readonly.txt", "shared.txt"] {
        space.write(name, "before\n");
    }
    readonly("readonly.txt", true);
    let granted = Command::new("icacls")
        .arg(space.root.join("shared.txt"))
        .args(["/inheritance:d", "/grant", "*S-1-1-0:(R)"])
        .output()
        .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let shared = access("shared.txt");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    for name in ["held.txt", "shared.txt"] {
        tracker.tool(&space, name, "agent\n");
    }
    tracker.tool_with(&space, "readonly.txt", || {
        readonly("readonly.txt", false);
        space.write("readonly.txt", "agent\n");
    });
    // others may read and write it, and not rename it
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(space.root.join("held.txt"))
        .unwrap();
    assert_eq!(
        tracker.back(checkpoint, false),
        pairs(&[
            ("held.txt", "blocked"),
            ("readonly.txt", "restored"),
            ("shared.txt", "restored")
        ])
    );
    assert_eq!(space.read("held.txt").unwrap(), "agent\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
    drop(held);
    assert_eq!(tracker.back(checkpoint, false).len(), 3);
    for name in ["held.txt", "readonly.txt", "shared.txt"] {
        assert_eq!(space.read(name).unwrap(), "before\n");
    }
    let found = std::fs::metadata(space.root.join("readonly.txt")).unwrap();
    assert!(found.permissions().readonly());
    readonly("readonly.txt", false);
    assert_eq!(access("shared.txt"), shared);
}

/// Two files with the same bytes are copied at the same moment, and Windows does not let the
/// second copy replace the first: that one serves both.
#[test]
fn a_copy_another_thread_just_made_is_good_enough() {
    let space = plain();
    space.write("a.txt", "same\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    let watch = |text: &str| {
        hooks::COPY_IN_USE.set(true);
        let watch = tracker.watch_file(&space.root.join("a.txt"), None);
        hooks::COPY_IN_USE.set(false);
        space.write("a.txt", text);
        watch.unwrap().finish().unwrap();
    };
    watch("agent\n");
    let back = tracker.back(checkpoint, false);
    assert_eq!(back, pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "same\n");
}

/// Once files are back, what cannot be read any more is said in the report, which is not lost.
#[test]
fn a_journal_that_cannot_be_read_after_the_files_are_back_keeps_the_report() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    let store = tracker.inner.lock().unwrap().journal.place().0;
    hooks::set(Some(Box::new(move |step, _| {
        if step == "decided" {
            store.execute_batch("UPDATE ui_checkpoints SET restore_json='{'");
        }
    })));
    let restored = tracker.restore(checkpoint, &with_commands());
    hooks::set(None);
    let report = restored.unwrap();
    assert_eq!(outcomes(&report), pairs(&[("a.txt", "restored")]));
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("written down as ended")),
        "{:?}",
        report.notes
    );
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
}

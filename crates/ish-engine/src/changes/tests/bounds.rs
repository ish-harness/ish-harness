//! What the record may cost, and what it does with what it cannot read or with what others left.

use super::super::spot::Spot;
use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LONG: Duration = Duration::from_secs(60);

fn sql(space: &Space, sql: &str) -> usize {
    let open = rusqlite::Connection::open(space.file()).unwrap();
    open.busy_timeout(LONG).unwrap();
    open.execute(sql, []).unwrap()
}

fn count(space: &Space, sql: &str) -> i64 {
    let open = rusqlite::Connection::open(space.file()).unwrap();
    open.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn sources(tracker: &ChangeTracker) -> Vec<(String, bool)> {
    let changes = tracker.all_changes(None).unwrap();
    let source = |file: &ChangedFile| {
        let theirs = matches!(file.certainty, Certainty::Unclear { .. });
        (file.path.clone(), theirs)
    };
    changes.files.iter().map(source).collect()
}

/// A session that changed 20,000 files says which: as many are read as are listed, and its calls
/// go on meanwhile.
#[test]
fn the_list_of_many_files_holds_up_no_call() {
    let space = repo();
    // however slow the machine is
    let limits = Limits {
        scan_time: Duration::from_secs(600),
        ..Limits::default()
    };
    let tracker = space.tracker_with("s", limits);
    tracker.turn();
    tracker.command(|| {
        for at in 0..20_000 {
            space.write(&format!("many/{}/{at}.txt", at % 100), "x\n");
        }
    });
    // each file must be read again, also where the look came long after the writes
    {
        let mut live = tracker.inner.lock().unwrap();
        for entry in live.last.as_mut().unwrap().view.values_mut() {
            entry.again = true;
        }
    }
    let (asks, asked) = mpsc::channel();
    let (goes_on, waits) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let listing = scope.spawn(|| {
            let compared = Rc::new(Cell::new(0));
            let count = compared.clone();
            hooks::set(Some(Box::new(move |step, _| {
                if step == "compared" {
                    count.set(count.get() + 1);
                    if count.get() == 1 {
                        asks.send(()).unwrap();
                        waits
                            .recv_timeout(LONG)
                            .expect("the call waits for the list");
                    }
                }
            })));
            let few = Asked {
                files: 50,
                diff: false,
            };
            let changes = tracker.changes(None, few).unwrap();
            hooks::set(None);
            (changes, compared.get())
        });
        asked.recv_timeout(LONG).unwrap();
        tracker.tool(&space, "a.txt", "agent\n");
        goes_on.send(()).unwrap();
        let (changes, compared) = listing.join().unwrap();
        assert_eq!(changes.files.len(), 50);
        assert!(changes.truncated);
        assert!(compared <= 50, "{compared}");
        for file in &changes.files {
            assert_eq!((file.added, &file.diff), (Some(1), &None), "{file:?}");
            assert!(!file.changed_since, "{file:?}");
        }
    });
}

/// A file that looks as it did when it was last read is not read again.
#[test]
fn a_file_known_to_be_the_same_is_not_read_for_the_list() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "agent\n");
        space.write("new.txt", "agent\n");
    });
    // the look was long enough after the write
    {
        let mut live = tracker.inner.lock().unwrap();
        for entry in live.last.as_mut().unwrap().view.values_mut() {
            entry.again = false;
        }
    }
    let read = Rc::new(RefCell::new(Vec::new()));
    let list = read.clone();
    hooks::set(Some(Box::new(move |step, path| {
        if step == "compared" {
            list.borrow_mut().push(path.to_path_buf());
        }
    })));
    let same = |tracker: &ChangeTracker| {
        let changes = tracker.all_changes(None).unwrap();
        let same: Vec<bool> = changes
            .files
            .iter()
            .map(|file| !file.changed_since)
            .collect();
        same
    };
    assert_eq!(same(&tracker), [true, true]);
    assert!(read.borrow().is_empty(), "{read:?}");
    space.write("a.txt", "the user's\n");
    assert_eq!(same(&tracker), [false, true]);
    hooks::set(None);
    assert_eq!(*read.borrow(), [space.root.join("a.txt")]);
}

/// What another session wrote and nobody can read concerns its file, and no other.
#[test]
fn a_row_nobody_can_read_stands_for_a_change_of_another_session() {
    let space = repo();
    let (ours, theirs) = (space.tracker("ours"), space.tracker("theirs"));
    ours.turn();
    theirs.turn();
    let command = ours.begin_command(None).unwrap();
    theirs.tool(&space, "a.txt", "theirs\n");
    space.write("sub/b.txt", "command\n");
    let broken = "UPDATE ui_file_changes SET detail_json='{' WHERE session_id='theirs'";
    assert_eq!(sql(&space, broken), 1);
    command.finish(false).unwrap();
    let listed = |all: &[(&str, bool)]| -> Vec<(String, bool)> {
        all.iter().map(|(a, b)| (a.to_string(), *b)).collect()
    };
    assert_eq!(
        sources(&ours),
        listed(&[("a.txt", true), ("sub/b.txt", false)])
    );
    let checkpoint = ours.turn();
    ours.tool(&space, "new.txt", "ours\n");
    assert_eq!(
        ours.back(checkpoint, false),
        pairs(&[("new.txt", "removed")])
    );

    // a command of theirs, of which it is not known where it ran
    ours.turn();
    let command = ours.begin_command(None).unwrap();
    theirs.command(|| {});
    let broken = "UPDATE ui_command_periods SET folders_json='{' WHERE session_id='theirs'";
    assert_eq!(sql(&space, broken), 1);
    space.write("sub/b.txt", "whose\n");
    command.finish(false).unwrap();
    assert_eq!(
        sources(&ours),
        listed(&[("a.txt", true), ("sub/b.txt", true)])
    );
}

/// What the files were before a command is of no use once the command ended: it goes at the start
/// of the next host, unless the command was cut short or the session is open.
#[test]
fn what_a_killed_process_left_of_the_files_goes_at_the_next_start() {
    let space = many(1200);
    for id in ["ended", "cut", "open"] {
        let tracker = space.tracker(id);
        tracker.turn();
        let command = tracker.begin_command(None).unwrap();
        if id == "cut" {
            std::mem::forget(command);
        } else {
            command.finish(false).unwrap();
        }
        // the process is killed
        std::mem::forget(tracker);
    }
    let of = |id: &str| {
        count(
            &space,
            &format!("SELECT count(*) FROM ui_file_states WHERE session_id='{id}'"),
        )
    };
    assert_eq!([of("ended"), of("cut"), of("open")], [1203; 3]);
    sql(
        &space,
        "UPDATE ui_session_owners SET host='alive' WHERE session_id='open'",
    );
    let store = space.sessions("other");
    forget_left_files(&store, |owner| owner.host == "alive").unwrap();
    assert_eq!([of("ended"), of("cut"), of("open")], [0, 1203, 1203]);
}

/// A turn starts without reading every checkpoint the session has.
#[test]
fn a_turn_reads_the_last_checkpoint_only() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.back(first, false);
    hooks::READ_ALL.set(0);
    let seq = tracker.turn();
    assert_eq!(seq, 3);
    assert_eq!(hooks::READ_ALL.get(), 0);
}

/// What could not be removed does not count as free.
#[test]
fn only_what_is_gone_counts_as_freed() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    let name = super::super::objects::hash(b"a\n");
    let copy = space.copies().join("s").join(&name[..2]).join(&name[2..]);
    // no file any more, and so not to be removed as one
    std::fs::remove_file(&copy).unwrap();
    std::fs::create_dir(&copy).unwrap();
    let cleared = tracker.clear_checkpoint_files(None).unwrap();
    assert_eq!(cleared.freed_bytes, "agent\n".len() as u64);
}

/// A session is let go of on a thread that runs others: nothing there waits for the store.
#[test]
fn letting_go_of_a_tracker_blocks_no_async_thread() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.command(|| {});
    let other = rusqlite::Connection::open(space.file()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let began = Instant::now();
        drop(tracker);
        // the write itself waits for ten seconds
        assert!(began.elapsed() < Duration::from_secs(5));
    });
    other.execute_batch("ROLLBACK").unwrap();
    drop(runtime);
    assert_eq!(count(&space, "SELECT count(*) FROM ui_file_states"), 0);
}

/// Between git's list of the index and its look at the files somebody stages an edit: the object
/// listed first is not what the file held when the command began.
#[test]
fn an_index_that_changes_during_a_look_is_not_believed() {
    let space = many(250);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    let root = space.root.clone();
    let ran = Rc::new(Cell::new(false));
    let told = ran.clone();
    hooks::set(Some(Box::new(move |step, _| {
        if step == "listed" && !told.replace(true) {
            std::fs::write(root.join("many/0007.txt"), "user 7\n").unwrap();
            run(&root, &["add", "many/0007.txt"]);
        }
    })));
    let command = tracker.begin_command(None).unwrap();
    hooks::set(None);
    assert!(ran.get());
    space.write("many/0007.txt", "agent 7\n");
    command.finish(false).unwrap();
    tracker.back(checkpoint, true);
    assert_eq!(space.read("many/0007.txt").unwrap(), "user 7\n");
}

/// An ignore file that ignores itself, or that stands above the session's folder, lists files
/// that were there before when it changes: they are not the command's.
#[test]
fn an_ignore_file_git_does_not_list_is_among_the_rules() {
    for (rules, then, folder) in [
        ("gen/.gitignore", "\n", ""),
        // git ignores it before and after
        ("gen/.gitignore", ".gitignore\n", ""),
        (".gitignore", "\n", "gen"),
    ] {
        let space = repo();
        space.write(rules, "*\n");
        space.write("gen/theirs.txt", "user\n");
        space.write("gen/seen.txt", "seen\n");
        run(&space.root, &["add", "-f", "gen/seen.txt"]);
        later(50);
        let folders = [space.root.join(folder)];
        let store = space.sessions("s");
        let tracker = ChangeTracker::open(&store, "s", &folders, Limits::default()).unwrap();
        let checkpoint = tracker.turn();
        tracker.command(|| space.write(rules, then));
        let theirs = space.root.join("gen/theirs.txt");
        let selection = Selection {
            paths: Some(vec![theirs]),
            include_command_changes: true,
        };
        let report = tracker.restore(checkpoint, &selection).unwrap();
        assert_eq!(report.files.len(), 1, "{rules} {then:?}: {report:?}");
        let left = space.read("gen/theirs.txt");
        assert_eq!(left.unwrap(), "user\n", "{rules} {then:?}");
    }
}

/// A command moved a file here whose bytes cannot be kept: even when it is named it is not
/// removed.
#[test]
fn a_file_that_cannot_be_kept_is_not_removed() {
    for full in [false, true] {
        let space = plain();
        let outside = space.root.with_file_name("theirs.bin");
        std::fs::write(&outside, "the only copy").unwrap();
        let limits = Limits {
            file_bytes: if full { 1000 } else { 10 },
            ..Limits::default()
        };
        let tracker = space.tracker_with("s", limits);
        let checkpoint = tracker.turn();
        hooks::DISK_FULL.set(full);
        tracker.command(|| std::fs::rename(&outside, space.root.join("moved.bin")).unwrap());
        let selection = Selection {
            paths: Some(vec![space.root.join("moved.bin")]),
            include_command_changes: true,
        };
        let report = tracker.restore(checkpoint, &selection).unwrap();
        hooks::DISK_FULL.set(false);
        let word = match &report.files[0].outcome {
            Outcome::NotRestored {
                why: Decision::Unavailable { reason },
            } => reason.word,
            other => panic!("{other:?}"),
        };
        let expected = if full {
            RecordReason::DiskFull
        } else {
            RecordReason::TooLarge
        };
        assert_eq!(word, expected);
        assert_eq!(space.read("moved.bin").unwrap(), "the only copy");
    }
}

/// A copy that is not what was written is called damaged, and one that is gone cleared.
#[test]
fn a_damaged_copy_is_called_so() {
    for (damaged, word) in [
        (true, RecordReason::Damaged),
        (false, RecordReason::Cleared),
    ] {
        let space = repo();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "a.txt", "agent\n");
        let name = super::super::objects::hash(b"a\n");
        let copy = space.copies().join("s").join(&name[..2]).join(&name[2..]);
        if damaged {
            std::fs::write(&copy, "b\n").unwrap();
        } else {
            std::fs::remove_file(&copy).unwrap();
        }
        let report = tracker.restore(checkpoint, &Selection::default()).unwrap();
        match &report.files[0].outcome {
            Outcome::NotRestored {
                why: Decision::Unavailable { reason },
            } => assert_eq!(reason.word, word),
            other => panic!("{other:?}"),
        }
        assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    }
}

#[test]
fn a_stored_name_that_is_no_hash_is_damage_of_its_record() {
    // Too short to be split in two, and one whose second byte lies inside a character.
    for name in ["", "a", "aé"] {
        let space = repo();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "a.txt", "agent\n");
        let records = rusqlite::Connection::open(space.file()).unwrap();
        let kept = super::super::objects::hash(b"a\n");
        let changed = records
            .execute(
                "UPDATE ui_file_changes SET detail_json=replace(detail_json, ?1, ?2) WHERE instr(detail_json, ?1)",
                [kept.as_str(), name],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let read = tracker.inner.objects.get(name).unwrap_err();
        assert_eq!(read.word, RecordReason::Damaged, "{name:?}");
        let report = tracker.restore(checkpoint, &Selection::default()).unwrap();
        match &report.files[0].outcome {
            Outcome::NotRestored {
                why: Decision::Unavailable { reason },
            } => assert_eq!(reason.word, RecordReason::Damaged, "{name:?}"),
            other => panic!("{name:?}: {other:?}"),
        }
        assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    }
}

/// What a killed process had half copied goes when its session is opened again.
#[test]
fn a_half_written_copy_goes() {
    let space = repo();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    let folder = space.copies().join("s");
    let used = tracker.files_bytes();
    drop(tracker);
    let part = folder.join("0123.part");
    std::fs::write(&part, "half").unwrap();
    let tracker = space.tracker("s");
    assert!(!part.exists());
    assert_eq!(tracker.files_bytes(), used);
}

/// An ignore file too long to compare is not read: whatever it holds, it counts as changed.
#[test]
fn a_long_ignore_file_is_not_read() {
    use super::super::scan::rule_of;
    let space = plain();
    let path = space.root.join("rules");
    std::fs::write(&path, "*.log\n").unwrap();
    let (_, seen) = Spot::at_path(&path).kind().unwrap();
    let number = seen.number();
    // its file system proves nothing
    hooks::UNPROVEN.lock().insert(number);
    assert_eq!(rule_of(&path), rule_of(&path));
    let long = vec![b'#'; super::super::objects::PIECE + 1];
    std::fs::write(&path, long).unwrap();
    assert_ne!(rule_of(&path), rule_of(&path));
    hooks::UNPROVEN.lock().remove(&number);
}

/// Where the file system proves nothing, an ignore file is read: one that is a pipe, or a link to a device, is
/// not. The read fails the test after a minute instead of holding it.
#[cfg(unix)]
#[test]
fn an_ignore_file_that_is_no_regular_file_is_not_read() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join(".gitignore");
    let status = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(status.success());
    let number = std::fs::metadata(&pipe).unwrap().ino();
    hooks::UNPROVEN.lock().insert(number);
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || done.send(super::super::scan::rule_of(&pipe)));
    let rule = result.recv_timeout(LONG);
    hooks::UNPROVEN.lock().remove(&number);
    rule.expect("no pipe is waited for");
}

/// What the user's own configuration ignores is left alone, and a change of it is a change of the
/// rules.
#[test]
fn what_the_users_own_settings_ignore_is_left_alone() {
    let space = repo();
    let home = space.root.with_file_name("home");
    let ignore = home.join(".config/git/ignore");
    std::fs::create_dir_all(ignore.parent().unwrap()).unwrap();
    std::fs::write(&ignore, "*.private\n").unwrap();
    hooks::HOMES.lock().insert(space.root.clone(), home);
    space.write("my.private", "user\n");
    later(50);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| {
        space.write("other.private", "x\n");
        space.write("new.txt", "x\n");
    });
    let listed = tracker.all_changes(None).unwrap().files;
    let listed: Vec<&str> = listed.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(listed, ["new.txt"]);
    tracker.command(|| std::fs::write(&ignore, "\n").unwrap());
    let selection = Selection {
        paths: Some(vec![space.root.join("my.private")]),
        include_command_changes: true,
    };
    tracker.restore(checkpoint, &selection).unwrap();
    assert_eq!(space.read("my.private").unwrap(), "user\n");
    hooks::HOMES.lock().remove(&space.root);
}

/// git has no time at all: the repository is not watched, on every system, and no change of the
/// command is put down to anybody.
#[test]
fn a_git_that_does_not_answer_in_time_is_ended() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    hooks::GIT_LIMIT.set(Some(Duration::ZERO));
    tracker.command(|| space.write("a.txt", "command\n"));
    hooks::GIT_LIMIT.set(None);
    let unwatched = tracker.unwatched();
    assert_eq!(unwatched.len(), 1);
    assert_eq!(unwatched[0].1.word, RecordReason::TooSlow);
    assert_eq!(tracker.back(checkpoint, true), pairs(&[]));
    assert_eq!(space.read("a.txt").unwrap(), "command\n");
}

/// The time for all files is over: no other is read, and none is said to be as it was left.
#[test]
fn a_list_of_changes_stops_when_its_time_is_over() {
    let space = plain();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "b.txt", "agent\n");
    let read = Rc::new(Cell::new(0));
    let count = read.clone();
    hooks::set(Some(Box::new(move |step, _| {
        if step == "compared" {
            count.set(count.get() + 1);
        }
    })));
    let in_time = tracker.all_changes(None).unwrap();
    assert_eq!(read.replace(0), 2);
    hooks::ALL_TIME.set(Some(Duration::ZERO));
    let late = tracker.all_changes(None).unwrap();
    hooks::ALL_TIME.set(None);
    hooks::set(None);
    assert_eq!(read.get(), 0);
    let same = |changes: &SessionChanges| -> Vec<bool> {
        let files = changes.files.iter();
        files.map(|file| !file.changed_since).collect()
    };
    assert_eq!(
        (same(&in_time), same(&late)),
        (vec![true; 2], vec![false; 2])
    );
}

/// What a tracker that was closed lets go of is not what the session, loaded again, has written
/// down since.
#[test]
fn a_closed_tracker_removes_nothing_when_it_is_dropped() {
    let space = plain();
    space.write("a.txt", "a\n");
    let closed = space.tracker("s");
    closed.turn();
    closed.close().unwrap();
    let tracker = space.tracker("s");
    tracker.turn();
    let rows = || -> i64 {
        let count = |conn: &rusqlite::Connection| {
            conn.query_row("SELECT COUNT(*) FROM ui_file_states", [], |row| row.get(0))
        };
        space.sessions("s").read(count).unwrap()
    };
    let watch = tracker.begin_command(None).unwrap();
    let before = rows();
    assert!(before > 0);
    drop(closed);
    assert_eq!(rows(), before);
    watch.finish(false).unwrap();
}

/// A file that a command moved here was there before the command: the preview says so, and it is
/// not removed unless it is named.
#[test]
fn a_file_moved_in_by_a_command_is_said_to_be_older() {
    let space = plain();
    let outside = space.root.with_file_name("kept.txt");
    std::fs::write(&outside, "mine\n").unwrap();
    // older than the command by more than the clock's ticks
    std::thread::sleep(std::time::Duration::from_millis(50));
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| {
        std::fs::rename(&outside, space.root.join("moved.txt")).unwrap();
        space.write("made.txt", "made\n");
    });
    let selection = Selection {
        paths: None,
        include_command_changes: false,
    };
    let plan = tracker.preview(first, &selection).unwrap();
    let why = |name: &str| {
        let file = plan.files.iter().find(|file| file.path == name).unwrap();
        match &file.decision {
            Decision::Leave { reason } => reason.clone(),
            other => panic!("{other:?}"),
        }
    };
    assert!(why("moved.txt").contains("older than the command"));
    assert!(!why("made.txt").contains("older than the command"));
    assert_eq!(
        tracker.back(first, true),
        pairs(&[("made.txt", "leave"), ("moved.txt", "leave")])
    );
}

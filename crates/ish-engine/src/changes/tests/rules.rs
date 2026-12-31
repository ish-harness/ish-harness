//! The rules a session's record keeps to whatever happens: whose edits are never undone, what a
//! repeated or interrupted restore does, what is never kept, and that nothing kept goes.

use super::*;
use ish_data_plane::redact::Redactor;

const KEY: &str = "sk-0123456789abcdefghijklmn";

fn masked(space: &Space) -> ChangeTracker {
    let tracker = space.tracker("s");
    tracker.mask_with(Redactor::new(vec![KEY.into()]));
    tracker
}

fn named(space: &Space, names: &[&str]) -> Selection {
    Selection {
        paths: Some(names.iter().map(|name| space.root.join(name)).collect()),
        include_command_changes: false,
    }
}

/// The agent edits, the user fixes a typo, the agent edits again: whatever runs meanwhile, the
/// user's edit is not undone, not even by name.
#[test]
fn a_users_edit_between_two_of_the_sessions_is_never_undone() {
    for meanwhile in ["nothing", "a command", "a background job"] {
        let space = repo();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        let command = match meanwhile {
            "nothing" => None,
            "a command" => Some(tracker.begin_command(None).unwrap()),
            _ => {
                tracker.begin_command(None).unwrap().finish(true).unwrap();
                None
            }
        };
        tracker.tool(&space, "a.txt", "agent, teh first\n");
        space.write("a.txt", "agent, the first\n");
        tracker.tool(&space, "a.txt", "agent, the first\nagent, the second\n");
        if let Some(command) = command {
            command.finish(false).unwrap();
        }
        let conflict = pairs(&[("a.txt", "conflict")]);
        assert_eq!(tracker.back(checkpoint, true), conflict, "{meanwhile}");
        let named = tracker.back_named(&space, checkpoint, &["a.txt"]);
        assert_eq!(named, conflict, "{meanwhile}");
        let text = space.read("a.txt").unwrap();
        assert_eq!(text, "agent, the first\nagent, the second\n");
        assert!(
            tracker.all_changes(None).unwrap().files[0].mixed,
            "{meanwhile}"
        );
    }
}

/// A file that already is as it was counts as restored, and nothing is done to it.
#[test]
fn a_restore_can_be_repeated() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "new.txt", "agent\n");
    let first = tracker.restore(checkpoint, &Selection::default()).unwrap();
    assert!(first.files.iter().all(|file| !file.already));
    let (kept, count) = (
        everything(&space.root),
        tracker.checkpoints().unwrap().len(),
    );
    let again = tracker.restore(checkpoint, &Selection::default()).unwrap();
    assert_eq!(
        outcomes(&again),
        pairs(&[("a.txt", "restored"), ("new.txt", "restored")])
    );
    assert!(again.files.iter().all(|file| file.already));
    assert_eq!(again.checkpoint, None);
    assert_eq!(everything(&space.root), kept);
    assert_eq!(tracker.checkpoints().unwrap().len(), count);

    // so does one the user put back
    let next = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    space.write("a.txt", "a\n");
    assert_eq!(tracker.back(next, false), pairs(&[("a.txt", "restored")]));
}

/// With a server running, one command's change can be undone and what was saved meanwhile stays.
#[test]
fn named_files_go_back_and_no_others() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.begin_command(None).unwrap().finish(true).unwrap();
    space.write("sub/b.txt", "user\n");
    let codemod = tracker.begin_command(None).unwrap();
    space.write("a.txt", "codemod\n");
    codemod.finish(true).unwrap();
    let chosen = named(&space, &["a.txt"]);
    let plan = tracker.preview(checkpoint, &chosen).unwrap();
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].decision, Decision::Restore);
    let report = tracker.restore(checkpoint, &chosen).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
    assert_eq!(space.read("sub/b.txt").unwrap(), "user\n");
    assert_eq!(
        tracker.back(checkpoint, false),
        pairs(&[("a.txt", "leave"), ("sub/b.txt", "leave")])
    );
}

/// The process ends in the middle: what it did not get to, or what something else wrote since, is
/// said after a restart until the same restore ran again.
#[test]
fn an_interrupted_restore_is_said_and_finished_by_the_next() {
    for written in [false, true] {
        let space = repo();
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool(&space, "a.txt", "agent\n");
        tracker.tool(&space, "sub/b.txt", "agent\n");
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hooks::set(Some(Box::new(|step, path| {
                assert!(
                    step != "noted" || !path.ends_with("b.txt"),
                    "the process ends"
                );
            })));
            let _ = tracker.restore(checkpoint, &Selection::default());
        }));
        hooks::set(None);
        assert!(died.is_err());
        drop(tracker);
        if written {
            space.write("sub/b.txt", "user\n");
        }
        let incomplete = |tracker: &ChangeTracker| {
            let checkpoints = tracker.checkpoints().unwrap();
            checkpoints[1].incomplete.clone()
        };
        let tracker = space.tracker("s");
        let open = incomplete(&tracker);
        assert_eq!(open.len(), 1, "{open:?}");
        assert!(Path::new(&open[0]).ends_with("sub/b.txt"), "{open:?}");
        let end = if written { "conflict" } else { "restored" };
        assert_eq!(
            tracker.back(checkpoint, false),
            pairs(&[("a.txt", "restored"), ("sub/b.txt", end)])
        );
        assert_eq!(incomplete(&tracker), Vec::<String>::new());
        let text = if written { "user\n" } else { "b\n" };
        assert_eq!(space.read("sub/b.txt").unwrap(), text);
    }
}

/// Writes `a.txt` and looks, until the look falls within the time in which a file counts as new: a machine that
/// stalls between the two gets another try.
fn look_while_new(space: &Space, tracker: &ChangeTracker, path: &std::path::Path) {
    for _ in 0..10 {
        let began = std::time::Instant::now();
        space.write("a.txt", "1\n");
        tracker.command(|| {});
        if tracker.inner.lock().unwrap().view_of(path).again {
            return;
        }
        assert!(
            began.elapsed() >= super::super::scan::SETTLED_AFTER,
            "a file written this second is not read again"
        );
    }
    panic!("no look came soon enough after the write");
}

/// A save right after the last look that changes neither the length nor (by a program that sets it
/// back) the time is seen, because a file so new is read again.
#[test]
fn a_file_written_just_before_a_look_is_read_at_the_next() {
    let space = repo();
    let path = space.root.join("a.txt");
    let tracker = space.tracker("s");
    tracker.turn();
    look_while_new(&space, &tracker, &path);
    let len = std::fs::metadata(&path).unwrap().len();
    tracker.command(|| space.write("a.txt", "2\n"));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), len);
    let changes = tracker.all_changes(None).unwrap();
    assert_eq!(changes.files[0].path, "a.txt");
}

/// As above where nothing tells the two apart: what the user saved within the same tick, as long
/// as what was read, is read at the next look and goes back.
#[test]
fn a_file_so_new_is_read_again_though_it_looks_the_same() {
    let space = repo();
    let path = space.root.join("a.txt");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    look_while_new(&space, &tracker, &path);
    space.write("a.txt", "2\n");
    let (_, seen) = super::super::spot::Spot::at_path(&path).kind().unwrap();
    {
        let mut live = tracker.inner.lock().unwrap();
        let name = super::super::paths::stored(&path).unwrap();
        let entry = live.last.as_mut().unwrap().view.get_mut(&name).unwrap();
        assert!(entry.again);
        entry.seen = Some(seen);
    }
    tracker.command(|| space.write("a.txt", "agent\n"));
    tracker.back(checkpoint, true);
    assert_eq!(space.read("a.txt").unwrap(), "2\n");
}

/// A file that holds a known key is never copied, whoever wrote it and whatever its name; it is
/// listed with the reason, and stays as it is.
#[test]
fn a_file_with_a_known_key_is_never_kept() {
    let space = repo();
    let text = format!("url = x\nkey = {KEY}\n");
    space.write("committed.toml", &text);
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "key"]);
    let tracker = masked(&space);
    let checkpoint = tracker.turn();
    tracker.tool(&space, "tool.toml", &text);
    tracker.tool(&space, "committed.toml", "url = x\n");
    tracker.command(|| space.write("command.toml", &text));
    let changes = tracker.all_changes(None).unwrap();
    assert_eq!(changes.files.len(), 3);
    for file in &changes.files {
        assert_eq!(file.diff, None, "{file:?}");
        assert!(
            file.omitted.as_ref().unwrap().contains("secret"),
            "{file:?}"
        );
    }
    let report = tracker
        .restore(
            checkpoint,
            &named(&space, &["tool.toml", "committed.toml", "command.toml"]),
        )
        .unwrap();
    assert!(outcomes(&report)
        .iter()
        .all(|(_, end)| end == "unavailable"));
    assert_eq!(space.read("tool.toml").unwrap(), text);
    drop(tracker);
    for (path, bytes) in everything(&space.store) {
        let found = bytes.windows(KEY.len()).any(|part| part == KEY.as_bytes());
        assert!(!found, "{}", path.display());
    }
}

/// However much a session copies, every checkpoint keeps working. Equal contents are kept once,
/// each checkpoint says what it added, and the user is told once.
#[test]
fn no_copy_is_ever_dropped() {
    let space = plain();
    let limits = Limits {
        warn_bytes: 10_000,
        ..Limits::default()
    };
    space.write("a.txt", "first\n");
    let mut notices = Vec::new();
    for at in 0..20u8 {
        // reopened each time: a restart says it no second time
        let tracker = space.tracker_with("s", limits);
        tracker.turn();
        let text = format!("{at:03}\n").repeat(250);
        tracker.tool(&space, "a.txt", &text);
        tracker.tool(&space, "same.txt", &text);
        notices.extend(tracker.take_notices());
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].code, NoticeCode::CheckpointFilesLarge);
    assert!(notices[0].message.contains("clear_checkpoint_files"));
    let tracker = space.tracker_with("s", limits);
    let checkpoints = tracker.checkpoints().unwrap();
    assert_eq!(checkpoints[0].files_bytes, 1000 + 6);
    assert!(checkpoints[1..].iter().all(|one| one.files_bytes == 1000));
    assert_eq!(tracker.files_bytes(), 20 * 1000 + 6);
    assert_eq!(
        tracker.back(1, false),
        pairs(&[("a.txt", "restored"), ("same.txt", "removed")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "first\n");
}

/// Too little space, or a write that fails for want of it, stops no call. It is said once a turn,
/// the files are listed as ones that cannot go back, and copying goes on once there is space.
#[test]
fn a_full_disk_is_said_once_a_turn_and_stops_nothing() {
    use std::sync::atomic::{AtomicU64, Ordering};
    const ROOM: u64 = (1 << 30) + 1000;
    for by_write in [false, true] {
        let space = repo();
        let tracker = space.tracker("s");
        let free = std::sync::Arc::new(AtomicU64::new(ROOM));
        let asked = free.clone();
        let ask = move |_: &Path| Some(asked.load(Ordering::Relaxed));
        tracker.inner.objects.ask_space(Box::new(ask));
        let fill = |full: bool| {
            if by_write {
                hooks::DISK_FULL.set(full);
            } else {
                // room for the copies, or for less than one of them
                free.store(if full { (1 << 30) + 1 } else { ROOM }, Ordering::Relaxed);
            }
        };
        let first = tracker.turn();
        fill(true);
        tracker.tool(&space, "a.txt", "agent\n");
        tracker.tool(&space, "sub/b.txt", "agent\n");
        let codes = || -> Vec<NoticeCode> {
            let notices = tracker.take_notices().into_iter();
            notices.map(|notice| notice.code).collect()
        };
        assert_eq!(codes(), [NoticeCode::DiskFull]);
        tracker.tool(&space, "a.txt", "agent, more\n");
        assert_eq!(codes(), []);
        tracker.turn();
        tracker.tool(&space, "a.txt", "agent, still\n");
        assert_eq!(codes(), [NoticeCode::DiskFull]);
        fill(false);
        let third = tracker.turn();
        tracker.tool(&space, "a.txt", "agent, last\n");
        assert_eq!(codes(), []);
        let checkpoints = tracker.checkpoints().unwrap();
        let states: Vec<_> = checkpoints.iter().map(|one| one.unavailable).collect();
        let full = Some(RecordReason::DiskFull);
        assert_eq!(states, [full, full, None]);
        assert_eq!(tracker.back(third, false), pairs(&[("a.txt", "restored")]));
        assert_eq!(space.read("a.txt").unwrap(), "agent, still\n");
        assert_eq!(
            tracker.back(first, false),
            pairs(&[("a.txt", "unavailable"), ("sub/b.txt", "unavailable")])
        );
        assert_eq!(space.read("a.txt").unwrap(), "agent, still\n");
    }
}

/// The files a command may change are copied before it runs. Those that found no space then are
/// copied at the next command, once there is some.
#[test]
fn what_found_no_space_is_copied_later() {
    let space = plain();
    space.write("a.txt", "first\n");
    let tracker = space.tracker("s");
    tracker.turn();
    hooks::DISK_FULL.set(true);
    tracker.command(|| {});
    hooks::DISK_FULL.set(false);
    // so long ago that no file is read again for being new
    tracker.inner.lock().unwrap().age_view();
    let next = tracker.turn();
    tracker.command(|| space.write("a.txt", "command\n"));
    assert_eq!(tracker.back(next, true), pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "first\n");
}

#[test]
fn the_system_says_how_much_space_is_free() {
    let space = plain();
    let limits = Limits {
        free_bytes: u64::MAX,
        ..Limits::default()
    };
    let folders = std::slice::from_ref(&space.root);
    let tracker = ChangeTracker::open(&space.sessions("s"), "s", folders, limits).unwrap();
    let free = super::super::objects::free_space;
    tracker.inner.objects.ask_space(Box::new(free));
    tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    assert_eq!(tracker.take_notices().len(), 1);
    assert_eq!(tracker.files_bytes(), 0);
}

/// The user clears the copies of the older checkpoints: those cannot restore files and say so,
/// the later ones still work, and nothing but copies is gone.
#[test]
fn cleared_checkpoints_say_so_and_the_later_ones_work() {
    let space = plain();
    space.write("a.txt", "first\n");
    space.write("other.txt", "other\n");
    let tracker = space.tracker("s");
    tracker.begin_with(|new| new.history = (0, 1)).unwrap();
    // copies every file of the folder
    tracker.command(|| space.write("a.txt", "one\n"));
    let second = tracker.turn();
    tracker.tool(&space, "a.txt", "two\n");
    let third = tracker.turn();
    tracker.tool(&space, "a.txt", "three\n");
    tracker.tool(&space, "made.txt", "three\n");

    assert!(tracker.clear_checkpoint_files(Some(9)).is_err());
    let running = tracker.begin_command(None).unwrap();
    assert!(tracker.clear_checkpoint_files(None).is_err());
    running.finish(false).unwrap();
    let call = tracker.watch_file(&space.root.join("a.txt"), None).unwrap();
    assert!(tracker.clear_checkpoint_files(None).is_err());
    call.finish().unwrap();

    let before = tracker.files_bytes();
    let cleared = tracker.clear_checkpoint_files(Some(second)).unwrap();
    assert_eq!(cleared.checkpoints_cleared, 2);
    // `first`, `one` and `other`; `two` is what the third goes back to
    assert_eq!(cleared.freed_bytes, 6 + 4 + 6);
    assert_eq!(tracker.files_bytes(), before - cleared.freed_bytes);
    drop(tracker);
    let tracker = space.tracker("s");
    let checkpoints = tracker.checkpoints().unwrap();
    let states: Vec<_> = checkpoints
        .iter()
        .map(|one| (one.unavailable, one.files, one.files_bytes > 0))
        .collect();
    let gone = Some(RecordReason::Cleared);
    assert_eq!(
        states,
        [(gone, 1, false), (gone, 1, false), (None, 2, true)]
    );
    assert_eq!(checkpoints[0].row.history, (0, 1));
    assert_eq!(tracker.all_changes(None).unwrap().files.len(), 2);
    let refused = pairs(&[("a.txt", "unavailable"), ("made.txt", "unavailable")]);
    assert_eq!(tracker.back(second, true), refused);
    assert_eq!(
        tracker.back(third, false),
        pairs(&[("a.txt", "restored"), ("made.txt", "removed")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "two\n");

    // everything, and the next turn is recorded as ever
    tracker.command(|| {});
    // so long ago that no file is read again for being new
    tracker.inner.lock().unwrap().age_view();
    let cleared = tracker.clear_checkpoint_files(None).unwrap();
    assert_eq!(cleared.checkpoints_cleared, 2);
    assert_eq!(tracker.files_bytes(), 0);
    let next = tracker.turn();
    tracker.command(|| space.write("other.txt", "command\n"));
    assert_eq!(
        tracker.back(next, true),
        pairs(&[("other.txt", "restored")])
    );
    assert_eq!(space.read("other.txt").unwrap(), "other\n");
}

/// Copies a running background job's changes are told from stay when the others are cleared.
#[test]
fn clearing_while_a_background_job_runs_keeps_what_it_may_change() {
    let space = plain();
    space.write("a.txt", "first\n");
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.begin_command(None).unwrap().finish(true).unwrap();
    tracker.clear_checkpoint_files(None).unwrap();
    let next = tracker.turn();
    space.write("a.txt", "job\n");
    tracker.background_ended().unwrap();
    assert_eq!(
        tracker.back_named(&space, next, &["a.txt"]),
        pairs(&[("a.txt", "restored")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "first\n");
}

/// In a large repository unchanged files are only named by their git object. The bytes git gives
/// for one that a command changed are not copied either when they hold a key.
#[test]
fn a_known_key_in_a_committed_file_is_not_kept() {
    let space = repo();
    for at in 0..300 {
        space.write(&format!("many/{at}.txt"), format!("{at}\n"));
    }
    space.write("many/key.toml", KEY);
    run(&space.root, &["add", "."]);
    run(&space.root, &["commit", "-q", "-m", "many"]);
    let tracker = masked(&space);
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("many/key.toml", "gone\n"));
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("many/key.toml", "unavailable")])
    );
    drop(tracker);
    // inside any file, the journal and its database among them
    for (path, bytes) in everything(&space.store) {
        let found = bytes.windows(KEY.len()).any(|part| part == KEY.as_bytes());
        assert!(!found, "{}", path.display());
    }
}

/// A write to the journal happens as a whole or not at all.
#[test]
fn a_turn_whose_checkpoint_cannot_be_written_leaves_none() {
    let space = plain();
    let tracker = space.tracker("s");
    tracker.turn();
    let other = rusqlite::Connection::open(space.file()).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON ui_checkpoints BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    assert!(tracker.begin_turn().is_err());
    assert_eq!(tracker.checkpoints().unwrap().len(), 1);
}

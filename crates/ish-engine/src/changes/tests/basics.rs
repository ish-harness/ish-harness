//! The ordinary course: prompts, calls, and going back.

use super::*;

#[test]
fn every_prompt_can_be_gone_back_to_with_and_without_git() {
    for space in [repo(), plain()] {
        space.write("a.txt", "a\n");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.tool(&space, "a.txt", "one\n");
        tracker.tool(&space, "new/made.txt", "made\n");
        let second = tracker.turn();
        tracker.command(|| space.write("a.txt", "two\n"));
        let third = tracker.turn();
        tracker.tool(&space, "a.txt", "three\n");
        assert_eq!([first, second, third], [1, 2, 3]);

        assert_eq!(tracker.back(third, true), pairs(&[("a.txt", "restored")]));
        assert_eq!(space.read("a.txt").unwrap(), "two\n");
        // what a command did goes back only when it is asked for
        assert_eq!(tracker.back(second, false), pairs(&[("a.txt", "leave")]));
        assert_eq!(tracker.back(second, true), pairs(&[("a.txt", "restored")]));
        assert_eq!(space.read("a.txt").unwrap(), "one\n");
        assert_eq!(
            tracker.back(first, true),
            pairs(&[("a.txt", "restored"), ("new/made.txt", "removed")])
        );
        assert_eq!(space.read("a.txt").unwrap(), "a\n");
        assert!(!space.root.join("new").exists());
        // nothing is left to do
        let again = Selection {
            paths: None,
            include_command_changes: true,
        };
        let again = tracker.restore(first, &again).unwrap();
        assert!(again.files.iter().all(|file| file.already), "{again:?}");
        assert_eq!(again.checkpoint, None);
    }
}

#[test]
fn a_restore_can_be_undone_and_survives_a_restart() {
    let space = repo();
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "new.txt", "new\n");
    drop(tracker);
    let tracker = space.tracker("s");
    let report = tracker.restore(first, &Selection::default()).unwrap();
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
    assert_eq!(space.read("new.txt"), None);
    drop(tracker);
    let tracker = space.tracker("s");
    let undo = report.checkpoint.unwrap();
    assert_eq!(
        tracker.checkpoints().unwrap().last().unwrap().kind,
        CheckpointKind::Restore { to: first }
    );
    tracker.back(undo, false);
    assert_eq!(space.read("a.txt").unwrap(), "agent\n");
    assert_eq!(space.read("new.txt").unwrap(), "new\n");
}

#[test]
fn what_the_user_changed_is_never_undone() {
    for space in [repo(), plain()] {
        space.write("a.txt", "a\n");
        space.write("sub/b.txt", "b\n");
        let tracker = space.tracker("s");
        let first = tracker.turn();
        tracker.command(|| space.write("a.txt", "agent\n"));
        // between two commands
        space.write("sub/b.txt", "user\n");
        space.write("mine.txt", "user\n");
        tracker.command(|| {});
        assert_eq!(tracker.back(first, true), pairs(&[("a.txt", "restored")]));
        assert_eq!(space.read("sub/b.txt").unwrap(), "user\n");
        assert_eq!(space.read("mine.txt").unwrap(), "user\n");

        // on top of the session's own change, and below it
        let second = tracker.turn();
        tracker.tool(&space, "a.txt", "agent\n");
        space.write("a.txt", "user\n");
        assert_eq!(tracker.back(second, true), pairs(&[("a.txt", "conflict")]));
        tracker.tool(&space, "a.txt", "agent again\n");
        assert_eq!(tracker.back(second, true), pairs(&[("a.txt", "conflict")]));
        assert_eq!(space.read("a.txt").unwrap(), "agent again\n");
    }
}

#[test]
fn a_checkpoint_and_a_restore_change_nothing_of_git() {
    let space = repo();
    space.write("staged.txt", "staged\n");
    run(&space.root, &["add", "staged.txt"]);
    let git = |space: &Space| {
        let mut all = everything(&space.root);
        all.retain(|path, _| path.starts_with(space.root.join(".git")));
        all
    };
    let before = git(&space);
    let tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.command(|| space.write("a.txt", "agent\n"));
    tracker.tool(&space, "sub/b.txt", "agent\n");
    assert_eq!(tracker.back(first, true).len(), 2);
    assert_eq!(git(&space), before);
}

#[test]
fn a_deleted_session_leaves_nothing() {
    let space = repo();
    for session in ["s", "Other/../s"] {
        let tracker = space.tracker(session);
        tracker.turn();
        tracker.tool(&space, "a.txt", session);
        drop(tracker);
    }
    let copies = || {
        std::fs::read_dir(space.store.join("copies"))
            .unwrap()
            .count()
    };
    assert_eq!(copies(), 2);
    remove_session(&space.store, "Other/../s").unwrap();
    assert_eq!(copies(), 1);
    sweep_sessions(&space.store, |id| id == "s").unwrap();
    assert_eq!(space.tracker("s").checkpoints().unwrap().len(), 1);
    sweep_sessions(&space.store, |_| false).unwrap();
    assert_eq!(copies(), 0);
    assert!(space.tracker("s").checkpoints().unwrap().is_empty());
}

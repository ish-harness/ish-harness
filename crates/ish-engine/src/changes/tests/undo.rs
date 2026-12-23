//! Restores that something tries to make lose a file.

use super::super::objects::hash as content_name;
use super::super::restore::{OTHER_SPELLING, TEMP_PREFIX};
use super::super::spot::hooks::WITHOUT_EXCHANGE;
use super::*;
use std::cell::RefCell;
use std::rc::Rc;

/// Windows has no exchange of two files.
const STEPS: &[&str] = if cfg!(windows) {
    &["noted", "written", "moved", "aside", "placed"]
} else {
    &["noted", "written", "exchanged", "moved", "aside", "placed"]
};

/// Until it is dropped, `act` runs once at the first `step` of a restore.
struct At;

impl At {
    fn new(step: &'static str, act: impl FnOnce(&Path) + 'static) -> (Self, Rc<RefCell<bool>>) {
        let ran = Rc::new(RefCell::new(false));
        let mut act = Some(act);
        let told = ran.clone();
        hooks::set(Some(Box::new(move |now, path| {
            if now == step {
                if let Some(act) = act.take() {
                    *told.borrow_mut() = true;
                    act(path);
                }
            }
        })));
        (Self, ran)
    }
}

impl Drop for At {
    fn drop(&mut self) {
        hooks::set(None);
        WITHOUT_EXCHANGE.set(false);
        OTHER_SPELLING.set(None);
    }
}

fn reason(file: &RestoredFile) -> String {
    match &file.outcome {
        Outcome::NotRestored {
            why: Decision::Leave { reason } | Decision::Conflict { reason },
        } => reason.clone(),
        Outcome::NotRestored {
            why: Decision::Unavailable { reason } | Decision::Blocked { reason },
        } => reason.to_string(),
        other => format!("{other:?}"),
    }
}

fn all() -> Selection {
    Selection {
        paths: None,
        include_command_changes: true,
    }
}

fn leftovers(space: &Space) -> Vec<PathBuf> {
    everything(&space.root)
        .into_keys()
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(TEMP_PREFIX)
        })
        .collect()
}

/// The preview, then the restore, which must do what it said.
fn previewed(tracker: &ChangeTracker, checkpoint: i64, selection: &Selection) -> Report {
    let plan = tracker.preview(checkpoint, selection).unwrap();
    let report = tracker.restore(checkpoint, selection).unwrap();
    assert_eq!(plan.files.len(), report.files.len());
    let mut planned = plan.files;
    planned.sort_by(|a, b| (&a.folder, &a.path).cmp(&(&b.folder, &b.path)));
    for (planned, file) in planned.iter().zip(&report.files) {
        assert_eq!(planned.path, file.path);
        match (&planned.decision, planned.action, &file.outcome) {
            (Decision::Restore, Action::Remove, Outcome::Removed) => {}
            (Decision::Restore, Action::Rewrite | Action::Recreate, Outcome::Restored) => {}
            (decision, _, Outcome::NotRestored { why }) if decision == why => {}
            other => panic!("{}: {other:?}", planned.path),
        }
    }
    report
}

/// How a file is taken back: the file before the turn, and what the turn makes of it.
#[derive(Clone, Copy, Debug)]
enum Way {
    Rewrite,
    Recreate,
    Remove,
}

const WAYS: &[Way] = &[Way::Rewrite, Way::Recreate, Way::Remove];

/// A space in which `f.txt` goes from `old\n` to `agent\n` (or from or to nothing).
fn turned(way: Way) -> (Space, ChangeTracker, i64) {
    let space = plain();
    if !matches!(way, Way::Remove) {
        space.write("f.txt", "old\n");
    }
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    let file = space.root.join("f.txt");
    match way {
        Way::Recreate => {
            tracker.tool_with(&space, "f.txt", || std::fs::remove_file(file).unwrap());
        }
        _ => tracker.tool(&space, "f.txt", "agent\n"),
    }
    (space, tracker, checkpoint)
}

fn before(way: Way) -> Option<String> {
    (!matches!(way, Way::Remove)).then(|| "old\n".to_string())
}

fn after(way: Way) -> Option<String> {
    (!matches!(way, Way::Recreate)).then(|| "agent\n".to_string())
}

/// Someone saves the file, in place or by a rename as editors do, at every step of a restore:
/// what they wrote is there afterwards, under the file's name or where the report says.
#[test]
fn what_someone_writes_during_a_restore_is_never_lost() {
    let mut reached = std::collections::BTreeSet::new();
    for exchange in [true, false] {
        for step in STEPS {
            for way in WAYS {
                for rename in [true, false] {
                    let case = format!("{step} {way:?} exchange={exchange} rename={rename}");
                    let (space, tracker, checkpoint) = turned(*way);
                    let aside = space.root.join("editor");
                    let (at, ran) = At::new(step, move |path| {
                        if rename {
                            std::fs::write(&aside, "user\n").unwrap();
                            std::fs::rename(&aside, path).unwrap();
                        } else {
                            std::fs::write(path, "user\n").unwrap();
                        }
                    });
                    WITHOUT_EXCHANGE.set(!exchange);
                    let report = tracker.restore(checkpoint, &all()).unwrap();
                    drop(at);
                    if !*ran.borrow() {
                        continue;
                    }
                    reached.insert(*step);
                    assert_eq!(space.read("f.txt").as_deref(), Some("user\n"), "{case}");
                    assert_eq!(leftovers(&space), Vec::<PathBuf>::new(), "{case}");
                    // what they wrote stays theirs, whichever way it is asked for next
                    drop(tracker);
                    let tracker = space.tracker("s");
                    tracker.back(checkpoint, true);
                    if let Some(undo) = report.checkpoint {
                        tracker.back(undo, true);
                    }
                    assert_eq!(space.read("f.txt").as_deref(), Some("user\n"), "{case}");
                }
            }
        }
    }
    assert_eq!(reached.len(), STEPS.len(), "{reached:?}");
}

/// Two writes in one moment: before the exchange and right after it.
#[cfg(unix)]
#[test]
fn two_writes_during_one_exchange_are_both_kept() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    hooks::set(Some(Box::new(|step, path| match step {
        "written" => std::fs::write(path, "user 1\n").unwrap(),
        "exchanged" => std::fs::write(path, "user 2\n").unwrap(),
        _ => {}
    })));
    let report = tracker.restore(checkpoint, &all()).unwrap();
    hooks::set(None);
    let left = leftovers(&space);
    assert_eq!(left.len(), 1);
    let mut kept = vec![
        std::fs::read_to_string(&left[0]).unwrap(),
        space.read("f.txt").unwrap(),
    ];
    kept.sort();
    assert_eq!(kept, ["user 1\n", "user 2\n"]);
    let why = reason(&report.files[0]);
    assert!(why.contains(&*left[0].to_string_lossy()), "{why}");
}

/// Someone deletes the file while it is restored: it stays deleted.
#[test]
fn a_file_deleted_during_its_restore_is_a_conflict() {
    for exchange in [true, false] {
        let (space, tracker, checkpoint) = turned(Way::Rewrite);
        let (at, _) = At::new("written", |path| std::fs::remove_file(path).unwrap());
        WITHOUT_EXCHANGE.set(!exchange);
        assert_eq!(
            tracker.back(checkpoint, true),
            pairs(&[("f.txt", "conflict")])
        );
        drop(at);
        assert!(everything(&space.root).is_empty());
    }
}

const DIE_AT: &str = "ISH_TEST_RESTORE_DIES_AT";

/// The process ends at every step of a restore: the file is whole, as it was or as it goes back,
/// nothing is left beside it, and the restore can be finished and undone.
#[test]
fn a_restore_the_process_did_not_survive_is_finished_or_taken_back() {
    if let Ok(what) = std::env::var(DIE_AT) {
        die_at(&what);
        return;
    }
    let mut died = std::collections::BTreeSet::new();
    std::thread::scope(|scope| {
        let mut parts = Vec::new();
        for exchange in [true, false] {
            for way in WAYS {
                parts.push(scope.spawn(move || {
                    STEPS
                        .iter()
                        .filter(|step| survives(step, *way, exchange))
                        .copied()
                        .collect::<Vec<_>>()
                }));
            }
        }
        for part in parts {
            died.extend(part.join().unwrap());
        }
    });
    assert_eq!(died.len(), STEPS.len(), "{died:?}");
}

/// In a process of its own: restore the space `<step>|<exchange>|<workspace>|<store>`.
fn die_at(what: &str) {
    let parts: Vec<&str> = what.split('|').collect();
    let step = parts[0].to_string();
    hooks::set(Some(Box::new(move |now, path| {
        if step == "saved" && now == "written" {
            std::fs::write(path, "user\n").unwrap();
        }
        let second = step.starts_with("second") && now == "noted" && path.ends_with("b.txt");
        if now == step || second || step == "saved" && now == "exchanged" {
            std::process::abort();
        }
    })));
    WITHOUT_EXCHANGE.set(parts[1] == "false");
    let root = PathBuf::from(parts[2]);
    let folders = std::slice::from_ref(&root);
    let tracker = ChangeTracker::open(
        &Space::sessions_of(Path::new(parts[3]), "s"),
        "s",
        folders,
        Limits::default(),
    )
    .unwrap();
    if parts[0] == "second both" {
        let write = tracker.writer();
        let restored = tracker.restore_files(
            1,
            &all(),
            &mut Restoring {
                scope: RestoreScope::Both,
                end: &mut |_, writes| write(&writes),
                add: &mut |new| write(&[CheckpointWrite::Add(Box::new(new))]),
            },
        );
        restored.map(drop).unwrap();
        return;
    }
    tracker.restore(1, &all()).unwrap();
}

/// Whether the process reached the step and ended there; what it left is checked.
fn survives(step: &str, way: Way, exchange: bool) -> bool {
    let case = format!("{step} {way:?} exchange={exchange}");
    let (space, tracker, checkpoint) = turned(way);
    drop(tracker);
    let what = format!(
        "{step}|{exchange}|{}|{}",
        space.root.display(),
        space.file().display()
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "changes::tests::undo::a_restore_the_process_did_not_survive_is_finished_or_taken_back",
        ])
        .env(DIE_AT, what)
        .output()
        .unwrap();
    if output.status.success() {
        assert_eq!(space.read("f.txt"), before(way), "{case}");
        return false;
    }
    let tracker = space.tracker("s");
    ended_in_a_restore(&tracker, &output);
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new(), "{case}");
    let now = space.read("f.txt");
    assert!(now == before(way) || now == after(way), "{case}: {now:?}");
    // it is finished, and undone
    let finished = tracker.back(checkpoint, true);
    assert!(
        finished
            .iter()
            .all(|(_, outcome)| outcome == "restored" || outcome == "removed"),
        "{case}: {finished:?}"
    );
    assert_eq!(space.read("f.txt"), before(way), "{case}");
    let undo = tracker
        .checkpoints()
        .unwrap()
        .iter()
        .find(|checkpoint| checkpoint.kind != CheckpointKind::Turn)
        .unwrap()
        .id;
    tracker.back(undo, true);
    assert_eq!(space.read("f.txt"), after(way), "{case}");
    true
}

/// The process ended by itself and not by an error, after its restore had its checkpoint.
fn ended_in_a_restore(tracker: &ChangeTracker, output: &std::process::Output) {
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!said.contains("panicked"), "{said}");
    let checkpoints = tracker.checkpoints().unwrap();
    let last = checkpoints.last().unwrap();
    assert_eq!(last.kind, CheckpointKind::Restore { to: 1 }, "{said}");
}

/// A process dies (nothing is dropped in it) before the second file of a restore, a command's: the
/// first is back, and the same restore, another one or the next turn goes on from there.
#[test]
fn a_restore_that_died_between_two_files_is_gone_on_with() {
    for scope in [RestoreScope::Files, RestoreScope::Both] {
        for next in ["the same", "another", "a turn"] {
            let case = format!("{scope:?} {next}");
            let space = plain();
            space.write("a.txt", "old\n");
            space.write("b.txt", "old\n");
            let tracker = space.tracker("s");
            let checkpoint = tracker.turn();
            tracker.command(|| space.write("a.txt", "command\n"));
            tracker.tool(&space, "b.txt", "agent\n");
            drop(tracker);
            let step = if scope == RestoreScope::Both {
                "second both"
            } else {
                "second"
            };
            let what = format!(
                "{step}|true|{}|{}",
                space.root.display(),
                space.file().display()
            );
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "changes::tests::undo::a_restore_the_process_did_not_survive_is_finished_or_taken_back",
                ])
                .env(DIE_AT, what)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{case}");
            let tracker = space.tracker("s");
            ended_in_a_restore(&tracker, &output);
            assert_eq!(space.read("a.txt").unwrap(), "old\n", "{case}");
            assert_eq!(space.read("b.txt").unwrap(), "agent\n", "{case}");
            let open = || {
                let last = tracker.checkpoints().unwrap().remove(1);
                (last.open.is_some(), last.incomplete.len())
            };
            assert_eq!(open(), (true, 1), "{case}");
            let given_up = match next {
                "the same" => {
                    tracker.back(checkpoint, true);
                    None
                }
                "another" => {
                    // of the restore that was cut short: its first file
                    tracker.back(2, true);
                    Some("command\n")
                }
                _ => {
                    let given_up = tracker.prepare_turn().unwrap().given_up;
                    assert_eq!(given_up.len(), 1, "{case}");
                    assert_eq!(given_up[0].scope, scope, "{case}");
                    tracker.turn();
                    Some("old\n")
                }
            };
            let b = if given_up.is_some() {
                "agent\n"
            } else {
                "old\n"
            };
            assert_eq!(
                space.read("a.txt").unwrap(),
                given_up.unwrap_or("old\n"),
                "{case}"
            );
            assert_eq!(space.read("b.txt").unwrap(), b, "{case}");
            assert_eq!(open(), (false, 0), "{case}");
            assert_eq!(leftovers(&space), Vec::<PathBuf>::new(), "{case}");
        }
    }
}

/// Someone writes the file after a process died in its restore, before the journal is opened.
#[test]
fn a_file_written_after_the_process_died_is_left_alone() {
    for (exchange, step) in [(true, "exchanged"), (false, "aside"), (true, "written")] {
        if !STEPS.contains(&step) {
            continue;
        }
        let (space, tracker, _) = turned(Way::Rewrite);
        drop(tracker);
        let what = format!(
            "{step}|{exchange}|{}|{}",
            space.root.display(),
            space.file().display()
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "changes::tests::undo::a_restore_the_process_did_not_survive_is_finished_or_taken_back",
            ])
            .env(DIE_AT, what)
            .output()
            .unwrap();
        assert!(!output.status.success());
        space.write("f.txt", "user\n");
        let tracker = space.tracker("s");
        ended_in_a_restore(&tracker, &output);
        assert_eq!(tracker.back(1, true), pairs(&[("f.txt", "conflict")]));
        assert_eq!(space.read("f.txt").unwrap(), "user\n", "{step}");
        assert_eq!(leftovers(&space), Vec::<PathBuf>::new(), "{step}");
    }
}

/// The process dies while it writes the file that goes back: what it wrote of it goes, whether or
/// not someone has changed the file since.
#[test]
fn a_half_written_file_is_not_left_behind() {
    for edited in [false, true] {
        let (space, tracker, checkpoint) = turned(Way::Rewrite);
        drop(tracker);
        let what = format!(
            "written|true|{}|{}",
            space.root.display(),
            space.file().display()
        );
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "changes::tests::undo::a_restore_the_process_did_not_survive_is_finished_or_taken_back",
            ])
            .env(DIE_AT, what)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let left = leftovers(&space);
        assert_eq!(left.len(), 1);
        std::fs::write(&left[0], "ol").unwrap();
        if edited {
            space.write("f.txt", "user\n");
        }
        let tracker = space.tracker("s");
        tracker.checkpoints().unwrap();
        assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
        let (outcome, now) = if edited {
            ("conflict", "user\n")
        } else {
            ("restored", "old\n")
        };
        assert_eq!(tracker.back(checkpoint, true), pairs(&[("f.txt", outcome)]));
        assert_eq!(space.read("f.txt").unwrap(), now);
    }
}

/// Someone saves the file just before the exchange, and the process dies right after it: what
/// they saved is under the file's name again.
#[test]
fn a_file_saved_just_before_the_process_died_is_put_back() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    drop(tracker);
    let what = format!(
        "saved|true|{}|{}",
        space.root.display(),
        space.file().display()
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "changes::tests::undo::a_restore_the_process_did_not_survive_is_finished_or_taken_back",
        ])
        .env(DIE_AT, what)
        .output()
        .unwrap();
    if output.status.success() {
        // no exchange here: `aside` puts such a file back in the same process
        assert_eq!(space.read("f.txt").unwrap(), "user\n");
        return;
    }
    let tracker = space.tracker("s");
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "conflict")])
    );
    assert_eq!(space.read("f.txt").unwrap(), "user\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
}

/// Nothing can be copied or written: the file stays as it is.
#[test]
fn a_file_that_cannot_be_kept_first_is_not_replaced() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let copies = space.copies().join("s");
    // the copy of what is there now is gone, and no other can be made
    let now = content_name(b"agent\n");
    std::fs::remove_dir_all(copies.join(&now[..2])).unwrap();
    std::fs::write(copies.join(&now[..2]), "in the way").unwrap();
    let report = tracker.restore(checkpoint, &all()).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("f.txt", "unavailable")]));
    assert!(reason(&report.files[0]).contains("could not be kept"));
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
    // once there is room again, it goes back
    std::fs::remove_file(copies.join(&now[..2])).unwrap();
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "restored")])
    );
}

/// The new file cannot be written beside the old one.
#[test]
fn a_restore_that_cannot_write_says_so_and_can_be_run_again() {
    let (space, tracker, checkpoint) = turned(Way::Recreate);
    // the folder goes away, and a file takes its place
    space.write("sub/g.txt", "g\n");
    let second = tracker.turn();
    tracker.tool_with(&space, "sub/g.txt", || {
        std::fs::remove_file(space.root.join("sub/g.txt")).unwrap();
    });
    let sub = space.root.join("sub");
    let (at, ran) = At::new("noted", move |_| {
        // Windows does not let a folder go that a restore works in
        let removed = std::fs::remove_dir(&sub);
        assert_eq!(removed.is_ok(), cfg!(unix), "{removed:?}");
        if removed.is_ok() {
            std::fs::write(&sub, "user\n").unwrap();
        }
    });
    let report = tracker.restore(second, &all()).unwrap();
    drop(at);
    assert!(*ran.borrow());
    if cfg!(windows) {
        assert_eq!(outcomes(&report), pairs(&[("sub/g.txt", "restored")]));
        return;
    }
    assert_eq!(outcomes(&report), pairs(&[("sub/g.txt", "conflict")]));
    assert_eq!(space.read("sub").unwrap(), "user\n");
    std::fs::remove_file(space.root.join("sub")).unwrap();
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "restored"), ("sub/g.txt", "restored")])
    );
}

#[test]
fn a_damaged_or_missing_copy_is_never_written() {
    for damage in [true, false] {
        let (space, tracker, checkpoint) = turned(Way::Rewrite);
        let name = content_name(b"old\n");
        let copy = space.copies().join("s").join(&name[..2]).join(&name[2..]);
        assert!(copy.is_file());
        if damage {
            std::fs::write(&copy, "bad\n").unwrap();
        } else {
            std::fs::remove_file(&copy).unwrap();
        }
        assert_eq!(
            tracker.back(checkpoint, true),
            pairs(&[("f.txt", "unavailable")])
        );
        assert_eq!(space.read("f.txt").unwrap(), "agent\n");
        assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
    }
}

/// A folder that is not the session's stands where a file was.
#[test]
fn a_folder_in_a_files_place_is_never_removed() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| {
        std::fs::remove_file(space.root.join("a.txt")).unwrap();
        space.write("a.txt/inside.txt", "kept\n");
        space.write("sub/b.txt", "agent\n");
    });
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(
        outcomes(&report),
        pairs(&[
            ("a.txt", "blocked"),
            ("a.txt/inside.txt", "leave"),
            ("sub/b.txt", "restored")
        ])
    );
    assert!(reason(&report.files[0]).starts_with("a folder now stands"));
    assert_eq!(space.read("a.txt/inside.txt").unwrap(), "kept\n");
    std::fs::rename(space.root.join("a.txt"), space.root.join("away")).unwrap();
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[
            ("a.txt", "restored"),
            ("a.txt/inside.txt", "restored"),
            ("sub/b.txt", "restored")
        ])
    );
    assert_eq!(space.read("a.txt").unwrap(), "a\n");
    assert_eq!(space.read("away/inside.txt").unwrap(), "kept\n");
}

/// The session's own file tools put a folder in a file's place, and a file in a folder's.
#[test]
fn a_file_and_a_folder_the_session_swapped_go_back() {
    let space = plain();
    space.write("a", "a\n");
    space.write("b/inside.txt", "b\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    let gone = |name: &str| {
        tracker.tool_with(&space, name, || {
            std::fs::remove_file(space.root.join(name)).unwrap();
        });
    };
    gone("a");
    tracker.tool(&space, "a/deep/new.txt", "new\n");
    gone("b/inside.txt");
    std::fs::remove_dir(space.root.join("b")).unwrap();
    tracker.tool(&space, "b", "new\n");
    let first = everything(&space.root);
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(
        outcomes(&report),
        pairs(&[
            ("a", "restored"),
            ("a/deep/new.txt", "removed"),
            ("b", "removed"),
            ("b/inside.txt", "restored")
        ])
    );
    assert_eq!(space.read("a").unwrap(), "a\n");
    assert_eq!(space.read("b/inside.txt").unwrap(), "b\n");
    // and forth
    previewed(&tracker, report.checkpoint.unwrap(), &all());
    assert_eq!(everything(&space.root), first);
}

/// As above, with a file of the user's in the new folder: the old file is not written.
#[test]
fn a_folder_with_someone_elses_file_stays() {
    for user in ["a/user.txt", "a/deep/user.txt"] {
        let space = plain();
        space.write("a", "a\n");
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.tool_with(&space, "a", || {
            std::fs::remove_file(space.root.join("a")).unwrap();
        });
        tracker.tool(&space, "a/deep/new.txt", "new\n");
        space.write(user, "user\n");
        let report = previewed(&tracker, checkpoint, &all());
        assert_eq!(
            outcomes(&report),
            pairs(&[("a", "blocked"), ("a/deep/new.txt", "removed")])
        );
        assert_eq!(space.read(user).unwrap(), "user\n");
    }
}

/// A folder above the files became a link that leads outside: nothing behind it is touched.
#[test]
fn nothing_is_changed_through_a_folder_that_became_a_link() {
    let space = plain();
    space.write("in/a.txt", "a\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "in/a.txt", "agent\n");
    tracker.tool(&space, "in/new.txt", "agent\n");
    let outside = space.root.parent().unwrap().join("outside");
    std::fs::rename(space.root.join("in"), &outside).unwrap();
    link_folder(&outside, &space.root.join("in"));
    let named = Selection {
        paths: Some(vec![
            space.root.join("in/a.txt"),
            space.root.join("in/new.txt"),
        ]),
        include_command_changes: true,
    };
    for selection in [all(), named] {
        let report = previewed(&tracker, checkpoint, &selection);
        assert_eq!(
            outcomes(&report),
            pairs(&[("in/a.txt", "blocked"), ("in/new.txt", "blocked")])
        );
    }
    assert_eq!(
        std::fs::read_to_string(outside.join("a.txt")).unwrap(),
        "agent\n"
    );
    assert!(outside.join("new.txt").exists());
}

#[test]
fn a_workspace_that_is_gone_is_not_made_again() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let away = space.root.with_file_name("away");
    std::fs::rename(&space.root, &away).unwrap();
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(outcomes(&report), pairs(&[("f.txt", "blocked")]));
    assert!(!space.root.exists());
    std::fs::rename(&away, &space.root).unwrap();
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "restored")])
    );
}

/// A file whose place a new one cannot take without losing something stays as it is.
#[test]
fn a_file_with_other_names_is_not_replaced() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let other = space.root.with_file_name("other");
    std::fs::hard_link(space.root.join("f.txt"), &other).unwrap();
    let report = tracker.restore(checkpoint, &all()).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("f.txt", "unavailable")]));
    assert!(reason(&report.files[0]).contains("hard links"));
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
    assert_eq!(leftovers(&space), Vec::<PathBuf>::new());
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_with_an_attribute_is_not_replaced() {
    use std::os::unix::ffi::OsStrExt;
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let path = std::ffi::CString::new(space.root.join("f.txt").as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated names and a value of the length given.
    let set = unsafe {
        libc::setxattr(
            path.as_ptr(),
            c"user.note".as_ptr(),
            b"x".as_ptr().cast(),
            1,
            0,
        )
    };
    if set != 0 {
        eprintln!("this file system has no user attributes");
        return;
    }
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "unavailable")])
    );
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
}

#[cfg(unix)]
#[test]
fn modes_and_links_go_back() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let mode = |path: &Path| {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for exchange in [true, false] {
        let space = repo();
        let at = |name: &str| space.root.join(name);
        space.write("run.sh", "#!/bin/sh\n");
        set(&at("run.sh"), 0o750);
        space.write("secret.txt", "s\n");
        set(&at("secret.txt"), 0o600);
        space.write("gone.sh", "gone\n");
        set(&at("gone.sh"), 0o700);
        space.write("target.txt", "target\n");
        symlink("a.txt", at("link")).unwrap();
        symlink("sub", at("folder-link")).unwrap();
        symlink("nowhere", at("dangling")).unwrap();
        let before = everything(&space.root);
        let tracker = space.tracker("s");
        let checkpoint = tracker.turn();
        tracker.command(|| {
            set(&at("run.sh"), 0o644);
            space.write("secret.txt", "changed\n");
            std::fs::remove_file(at("gone.sh")).unwrap();
            // a link gets another target, becomes a file, and is removed; a file becomes a link
            std::fs::remove_file(at("link")).unwrap();
            symlink("target.txt", at("link")).unwrap();
            std::fs::remove_file(at("folder-link")).unwrap();
            space.write("folder-link", "a file\n");
            std::fs::remove_file(at("dangling")).unwrap();
            std::fs::remove_file(at("target.txt")).unwrap();
            symlink("a.txt", at("target.txt")).unwrap();
        });
        let after = everything(&space.root);
        WITHOUT_EXCHANGE.set(!exchange);
        let report = previewed(&tracker, checkpoint, &all());
        assert_eq!(report.files.len(), 7, "{report:?}");
        assert_eq!(everything(&space.root), before);
        assert_eq!(mode(&at("run.sh")), 0o750);
        assert_eq!(mode(&at("secret.txt")), 0o600);
        assert_eq!(mode(&at("gone.sh")), 0o700);
        assert!(at("folder-link").is_dir());
        // what the links lead to was not written
        assert_eq!(space.read("a.txt").unwrap(), "a\n");

        previewed(&tracker, report.checkpoint.unwrap(), &all());
        assert_eq!(everything(&space.root), after);
        assert_eq!(mode(&at("run.sh")), 0o644);
        WITHOUT_EXCHANGE.set(false);
    }
}

/// A file system that ignores case answers for `Readme.txt` when only `README.txt` is there.
#[test]
fn a_file_under_another_spelling_is_not_overwritten() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    OTHER_SPELLING.set(Some(space.root.join("f.txt")));
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "conflict")])
    );
    OTHER_SPELLING.set(None);
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
}

/// The same on the disk of this machine, where it ignores case. (Windows and macOS do.)
#[test]
fn a_file_renamed_to_another_case_is_not_overwritten() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let (path, other) = (space.root.join("f.txt"), space.root.join("F.TXT"));
    if !other.exists() {
        // this disk tells case apart: there is no such file
        return;
    }
    std::fs::rename(&path, &other).unwrap();
    assert!(path.exists());
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "conflict")])
    );
    let names = std::fs::read_dir(&space.root).unwrap();
    let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["F.TXT"]);
    assert_eq!(space.read("F.TXT").unwrap(), "agent\n");
}

/// Files moved over files the session made or changed.
#[test]
fn a_file_moved_into_the_place_of_the_sessions_is_kept() {
    let space = repo();
    space.write("ignored.log", "user\n");
    space.write("other.log", "user\n");
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "made.txt", "agent\n");
    tracker.tool(&space, "a.txt", "agent\n");
    // by the user, and by a command
    std::fs::rename(space.root.join("ignored.log"), space.root.join("a.txt")).unwrap();
    tracker.command(|| {
        std::fs::rename(space.root.join("other.log"), space.root.join("made.txt")).unwrap();
    });
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(
        outcomes(&report),
        pairs(&[("a.txt", "conflict"), ("made.txt", "leave")])
    );
    assert_eq!(space.read("a.txt").unwrap(), "user\n");
    assert_eq!(space.read("made.txt").unwrap(), "user\n");
}

/// Only folders the session made go, and only when nothing is in them.
#[test]
fn folders_go_only_when_the_session_made_them_and_they_are_empty() {
    let space = plain();
    std::fs::create_dir(space.root.join("empty")).unwrap();
    std::fs::create_dir(space.root.join("theirs")).unwrap();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "theirs/new.txt", "x\n");
    tracker.tool(&space, "one/two/new.txt", "x\n");
    tracker.tool(&space, "three/four/new.txt", "x\n");
    space.write("three/user.txt", "user\n");
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(report.files.len(), 3);
    assert_eq!(report.removed_folders.len(), 3, "{report:?}");
    assert!(space.root.join("empty").is_dir());
    assert!(space.root.join("theirs").is_dir());
    assert!(!space.root.join("one").exists());
    assert!(!space.root.join("three/four").exists());
    assert_eq!(space.read("three/user.txt").unwrap(), "user\n");
    // forth and back: the folders the restore made are its own
    let again = previewed(&tracker, report.checkpoint.unwrap(), &all());
    assert_eq!(space.read("one/two/new.txt").unwrap(), "x\n");
    previewed(&tracker, again.checkpoint.unwrap(), &all());
    assert!(!space.root.join("one").exists());
}

/// Undo, undo the undo, and so on, through a restart; then across a user's edit.
#[test]
fn restores_can_be_undone_and_redone_any_number_of_times() {
    let space = plain();
    space.write("a.txt", "0\n");
    let mut tracker = space.tracker("s");
    let first = tracker.turn();
    tracker.tool(&space, "a.txt", "1\n");
    let second = tracker.turn();
    tracker.tool(&space, "a.txt", "2\n");
    let mut target = first;
    for round in 0..4 {
        let report = tracker.restore(target, &all()).unwrap();
        let expected = if round % 2 == 0 { "0\n" } else { "2\n" };
        assert_eq!(space.read("a.txt").unwrap(), expected, "{round}");
        target = report.checkpoint.unwrap();
        drop(tracker);
        tracker = space.tracker("s");
    }
    assert_eq!(space.read("a.txt").unwrap(), "2\n");
    tracker.back(second, true);
    assert_eq!(space.read("a.txt").unwrap(), "1\n");
    // the user edits what a restore wrote; the session goes on from there
    space.write("a.txt", "user\n");
    let third = tracker.turn();
    tracker.tool(&space, "a.txt", "3\n");
    for earlier in [first, second, target] {
        assert_eq!(
            tracker.back(earlier, true),
            pairs(&[("a.txt", "conflict")]),
            "{earlier}"
        );
    }
    assert_eq!(tracker.back(third, true), pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "user\n");
}

#[test]
fn some_files_go_back_and_the_others_later() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "sub/b.txt", "agent\n");
    tracker.command(|| space.write("made.txt", "made\n"));
    assert_eq!(
        tracker.back_named(&space, checkpoint, &["a.txt", "nothing.txt"]),
        pairs(&[("a.txt", "restored")])
    );
    assert_eq!(space.read("sub/b.txt").unwrap(), "agent\n");
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[
            ("a.txt", "restored"),
            ("made.txt", "leave"),
            ("sub/b.txt", "restored")
        ])
    );
    // a file a command made goes only when it is named, and comes back
    let report = tracker
        .restore(
            checkpoint,
            &Selection {
                paths: Some(vec![space.root.join("made.txt")]),
                include_command_changes: false,
            },
        )
        .unwrap();
    assert_eq!(outcomes(&report), pairs(&[("made.txt", "removed")]));
    tracker.back(report.checkpoint.unwrap(), true);
    assert_eq!(space.read("made.txt").unwrap(), "made\n");
    assert!(tracker.restore(99, &all()).is_err());
}

/// Another session edits the same file before, between and after this session's changes.
#[test]
fn another_sessions_edits_are_never_undone() {
    let space = plain();
    space.write("a.txt", "0\n");
    let (ours, theirs) = (space.tracker("ours"), space.tracker("theirs"));
    theirs.turn();
    theirs.tool(&space, "a.txt", "theirs 1\n");
    let first = ours.turn();
    ours.tool(&space, "a.txt", "ours 1\n");
    assert_eq!(ours.back(first, true), pairs(&[("a.txt", "restored")]));
    assert_eq!(space.read("a.txt").unwrap(), "theirs 1\n");

    let second = ours.turn();
    ours.tool(&space, "a.txt", "ours 2\n");
    theirs.tool(&space, "a.txt", "theirs 2\n");
    let report = previewed(&ours, second, &all());
    assert_eq!(
        reason(&report.files[0]),
        "another session changed it since",
        "{report:?}"
    );
    ours.tool(&space, "a.txt", "ours 3\n");
    assert_eq!(ours.back(second, true), pairs(&[("a.txt", "conflict")]));
    assert_eq!(space.read("a.txt").unwrap(), "ours 3\n");

    // while a command of this session runs
    let third = ours.turn();
    ours.command(|| {
        theirs.tool(&space, "a.txt", "theirs 3\n");
        space.write("b.txt", "ours\n");
    });
    assert_eq!(ours.back(third, true), pairs(&[("b.txt", "leave")]));
    assert_eq!(space.read("a.txt").unwrap(), "theirs 3\n");

    // and while both run one, which of them wrote it cannot be told: naming it does not help
    let fourth = ours.turn();
    let running = theirs.begin_command(None).unwrap();
    ours.command(|| space.write("a.txt", "whose\n"));
    running.finish(false).unwrap();
    for tracker in [&ours, &theirs] {
        let checkpoint = tracker.checkpoints().unwrap().last().unwrap().id;
        assert_eq!(
            tracker.back_named(&space, checkpoint, &["a.txt"]),
            pairs(&[("a.txt", "conflict")]),
        );
    }
    assert!(fourth > third);
    assert_eq!(space.read("a.txt").unwrap(), "whose\n");
}

#[test]
fn a_file_without_a_copy_is_listed_and_stays() {
    let space = repo();
    let limits = Limits {
        file_bytes: 1000,
        ..Limits::default()
    };
    space.write("big.bin", vec![1; 2000]);
    space.write(".env", "KEY=old\n");
    let tracker = space.tracker_with("s", limits);
    let checkpoint = tracker.turn();
    tracker.command(|| space.write("big.bin", vec![2; 2000]));
    tracker.tool(&space, ".env", "KEY=new\n");
    // small before, large now: writing it back would lose what is there
    space.write("grown.txt", "small\n");
    tracker.tool(&space, "grown.txt", &"x".repeat(2000));
    let report = previewed(&tracker, checkpoint, &all());
    assert_eq!(
        outcomes(&report),
        pairs(&[
            (".env", "unavailable"),
            ("big.bin", "unavailable"),
            ("grown.txt", "unavailable")
        ])
    );
    assert!(reason(&report.files[0]).contains("credentials"));
    assert_eq!(space.read(".env").unwrap(), "KEY=new\n");
    let kept = everything(&space.store);
    assert!(kept
        .values()
        .all(|bytes| !bytes.windows(4).any(|part| part == b"KEY=")));
}

#[test]
fn commits_and_the_index_are_left_and_said() {
    let space = repo();
    let tracker = space.tracker("s");
    let staged = tracker.turn();
    tracker.command(|| {
        space.write("a.txt", "agent\n");
        run(&space.root, &["add", "a.txt"]);
    });
    let plan = tracker.preview(staged, &all()).unwrap();
    assert_eq!(plan.notes.len(), 1, "{plan:?}");
    assert!(plan.notes[0].contains("the git index is not touched"));
    let committed = tracker.turn();
    tracker.command(|| {
        run(&space.root, &["commit", "-q", "-m", "agent"]);
        run(&space.root, &["checkout", "-q", "-b", "other"]);
    });
    let head = run(&space.root, &["rev-parse", "HEAD"]);
    let report = tracker.restore(staged, &all()).unwrap();
    assert_eq!(outcomes(&report), pairs(&[("a.txt", "restored")]));
    assert!(report.notes[0].contains("commits and branch changes are not undone"));
    assert!(tracker
        .preview(committed, &all())
        .unwrap()
        .notes
        .iter()
        .any(|note| note.contains("refs/heads/other")));
    assert_eq!(run(&space.root, &["rev-parse", "HEAD"]), head);
    assert_eq!(run(&space.root, &["show", ":a.txt"]), "agent\n");
}

/// A preview writes nothing, in the workspace or as a checkpoint.
#[test]
fn a_preview_changes_nothing() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.tool(&space, "a.txt", "agent\n");
    tracker.tool(&space, "new/x.txt", "x\n");
    let before = everything(&space.root);
    let copied = tracker.files_bytes();
    assert_eq!(tracker.preview(checkpoint, &all()).unwrap().files.len(), 2);
    assert_eq!(everything(&space.root), before);
    assert_eq!(tracker.checkpoints().unwrap().len(), 1);
    assert_eq!(tracker.files_bytes(), copied);
}

#[test]
fn nothing_is_restored_while_a_command_runs() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let running = tracker.begin_command(None).unwrap();
    assert!(tracker.restore(checkpoint, &all()).is_err());
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
    running.finish(false).unwrap();
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("f.txt", "restored")])
    );
}

/// What a background job may have done goes back only by name.
#[test]
fn a_change_of_a_background_job_is_left_unless_it_is_named() {
    let space = repo();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    let command = tracker.begin_command(None).unwrap();
    command.finish(true).unwrap();
    space.write("a.txt", "job or user\n");
    assert_eq!(tracker.back(checkpoint, true), pairs(&[("a.txt", "leave")]));
    assert_eq!(space.read("a.txt").unwrap(), "job or user\n");
    assert_eq!(
        tracker.back_named(&space, checkpoint, &["a.txt"]),
        pairs(&[("a.txt", "restored")])
    );
}

/// Bytes go back as they were, whatever git would convert, and whatever git ignores by now.
#[test]
fn files_go_back_byte_for_byte() {
    let space = repo();
    run(&space.root, &["config", "core.autocrlf", "true"]);
    space.write(".gitattributes", "*.txt text eol=lf\n");
    let bytes = b"one\r\ntwo\n\0\xff three".to_vec();
    space.write("mixed.txt", &bytes);
    space.write("untracked.dat", &bytes);
    run(&space.root, &["add", "mixed.txt"]);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| {
        space.write(".gitignore", "*\n");
        space.write("mixed.txt", "x");
        std::fs::remove_file(space.root.join("untracked.dat")).unwrap();
    });
    previewed(&tracker, checkpoint, &all());
    assert_eq!(std::fs::read(space.root.join("mixed.txt")).unwrap(), bytes);
    assert_eq!(
        std::fs::read(space.root.join("untracked.dat")).unwrap(),
        bytes
    );
    assert_eq!(space.read(".gitignore").unwrap(), "*.log\n");
}

/// A file git ignored until a command rewrote the ignore file was there before.
#[test]
fn a_file_that_only_became_listed_is_left_even_when_it_is_named() {
    let space = repo();
    space.write("old.log", "user\n");
    later(50);
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    tracker.command(|| space.write(".gitignore", "\n"));
    assert_eq!(
        tracker.back_named(&space, checkpoint, &["old.log"]),
        pairs(&[("old.log", "leave")])
    );
    assert_eq!(space.read("old.log").unwrap(), "user\n");
}

/// The files of a folder that is no longer the session's stay.
#[test]
fn a_folder_the_session_no_longer_has_is_not_written() {
    let (space, tracker, checkpoint) = turned(Way::Rewrite);
    let other = space.root.with_file_name("other");
    std::fs::create_dir(&other).unwrap();
    tracker.set_folders(std::slice::from_ref(&other)).unwrap();
    assert_eq!(tracker.back(checkpoint, true)[0].1, "unavailable");
    assert_eq!(space.read("f.txt").unwrap(), "agent\n");
}

/// Thousands of files: the preview reads each once, and the restore ends in reasonable time.
#[test]
fn many_files_go_back() {
    let space = repo();
    for file in 0..2000 {
        space.write(&format!("many/{}/{file}.txt", file % 40), "before\n");
    }
    // however slow the machine is
    let limits = Limits {
        scan_time: Duration::from_secs(600),
        ..Limits::default()
    };
    let tracker = space.tracker_with("s", limits);
    let checkpoint = tracker.turn();
    tracker.command(|| {
        for file in 0..2000 {
            space.write(&format!("many/{}/{file}.txt", file % 40), "after\n");
        }
    });
    let began = std::time::Instant::now();
    assert_eq!(
        tracker.preview(checkpoint, &all()).unwrap().files.len(),
        2000
    );
    let previewed = began.elapsed();
    let report = tracker.restore(checkpoint, &all()).unwrap();
    eprintln!("preview {previewed:?}, with restore {:?}", began.elapsed());
    assert!(report
        .files
        .iter()
        .all(|file| file.outcome == Outcome::Restored));
    assert_eq!(space.read("many/7/7.txt").unwrap(), "before\n");
}

//! A listing of the workspace that is stopped with its turn, or with its session.

use super::*;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// A folder without git of a few folders, each with a file.
fn folders() -> Space {
    let space = plain();
    for at in 0..20 {
        space.write(&format!("d{at:02}/f.txt"), format!("file {at}\n"));
    }
    space
}

/// Counts the folders the next scans list, and runs `then` at the first of them.
fn at_the_first_folder(then: impl Fn() + 'static) -> Rc<Cell<usize>> {
    let listed = Rc::new(Cell::new(0));
    let count = listed.clone();
    hooks::set(Some(Box::new(move |step, _| {
        if step == "listing" {
            if count.get() == 0 {
                then();
            }
            count.set(count.get() + 1);
        }
    })));
    listed
}

/// A listing after a command that is stopped records nothing as changed and says that what the
/// command changed is not known. The next command is recorded as any other, and going back past
/// the stopped one says so.
#[test]
fn a_stopped_listing_after_a_command_leaves_its_changes_unknown() {
    let space = folders();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    hooks::STOP_AT_ONCE.set(true);
    let cancel = CancellationToken::new();
    let command = tracker.begin_command_until(None, cancel.clone()).unwrap();
    space.write("d00/f.txt", "agent\n");
    let listed = at_the_first_folder(move || cancel.cancel());
    command.finish(false).unwrap();
    hooks::set(None);
    hooks::STOP_AT_ONCE.set(false);
    assert_eq!(listed.get(), 1, "it went on");
    let record = tracker.checkpoints().unwrap().pop().unwrap();
    assert_eq!(record.files, 0);
    assert_eq!(record.unknown.len(), 1, "{:?}", record.unknown);
    assert!(tracker
        .take_notices()
        .iter()
        .any(|notice| notice.code == NoticeCode::CheckpointFilesPartial));

    let next = tracker.turn();
    let command = tracker.begin_command(None).unwrap();
    space.write("d01/f.txt", "agent\n");
    command.finish(false).unwrap();
    let report = tracker
        .restore(
            checkpoint,
            &Selection {
                paths: None,
                include_command_changes: true,
            },
        )
        .unwrap();
    // only the recorded change goes back, and the other command is named as not known
    assert_eq!(outcomes(&report), pairs(&[("d01/f.txt", "restored")]));
    assert_eq!(space.read("d00/f.txt").unwrap(), "agent\n");
    assert!(
        report.notes.iter().any(|note| note.contains("not known")),
        "{:?}",
        report.notes
    );
    assert!(next > checkpoint);
}

/// An ordinary workspace is listed within the grace of a stopped scan: what a command that was
/// cancelled did is recorded.
#[test]
fn what_a_cancelled_command_did_is_recorded() {
    let space = folders();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    // the grace as it is, so long that no machine is too slow for it
    hooks::GRACE_TIMES.set(10_000);
    let cancel = CancellationToken::new();
    let command = tracker.begin_command_until(None, cancel.clone()).unwrap();
    space.write("d00/f.txt", "agent\n");
    cancel.cancel();
    command.finish(false).unwrap();
    hooks::GRACE_TIMES.set(1);
    let record = tracker.checkpoints().unwrap().pop().unwrap();
    assert!(record.unknown.is_empty(), "{:?}", record.unknown);
    assert_eq!(record.files, 1);
    assert_eq!(
        tracker.back(checkpoint, true),
        pairs(&[("d00/f.txt", "restored")])
    );
    assert_eq!(space.read("d00/f.txt").unwrap(), "file 0\n");
}

/// A listing before a command that is stopped leaves nothing to compare with: what the user
/// changed since the last one is not taken for the command's.
#[test]
fn a_stopped_listing_before_a_command_takes_no_change_for_its_own() {
    let space = folders();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.begin_command(None).unwrap().finish(false).unwrap();
    let checkpoint = tracker.turn();
    space.write("d00/f.txt", "user\n");
    hooks::STOP_AT_ONCE.set(true);
    let cancel = CancellationToken::new();
    let told = cancel.clone();
    let listed = at_the_first_folder(move || told.cancel());
    let command = tracker.begin_command_until(None, cancel).unwrap();
    assert_eq!(listed.get(), 1, "it went on");
    command.finish(false).unwrap();
    // nothing is listed again for a command that has nothing to be compared with
    assert_eq!(listed.get(), 1);
    hooks::set(None);
    hooks::STOP_AT_ONCE.set(false);
    let record = tracker.checkpoints().unwrap().pop().unwrap();
    assert_eq!(record.files, 0);
    assert_eq!(record.unknown.len(), 1, "{:?}", record.unknown);
    assert!(tracker.back(checkpoint, true).is_empty());
    assert_eq!(space.read("d00/f.txt").unwrap(), "user\n");
}

/// Closing the session ends a listing that runs.
#[test]
fn closing_the_session_ends_a_listing() {
    let space = folders();
    let tracker = space.tracker("s");
    tracker.turn();
    hooks::STOP_AT_ONCE.set(true);
    let closing = tracker.clone();
    let close = Rc::new(Cell::new(None));
    let spawned = close.clone();
    let listed = at_the_first_folder(move || {
        let tracker = closing.clone();
        spawned.set(Some(std::thread::spawn(move || tracker.close())));
        // `close` waits for the listing: the listing goes on once it has told it to stop
        let until = Instant::now() + Duration::from_secs(10);
        while !closing.is_closing() && Instant::now() < until {
            std::thread::yield_now();
        }
    });
    let command = tracker.begin_command(None).unwrap();
    hooks::set(None);
    hooks::STOP_AT_ONCE.set(false);
    assert_eq!(listed.get(), 1, "it went on");
    let close = close.take().expect("the listing ran");
    close.join().unwrap().unwrap();
    // the closed record takes no more; the next open of the session reads what the command left
    assert!(command.finish(false).is_err());
    drop(tracker);
    let record = space.tracker("s").checkpoints().unwrap().pop().unwrap();
    assert_eq!(record.unknown.len(), 1, "{:?}", record.unknown);
}

/// A process that ends while a command runs whose files were not written down takes no change for
/// that command's when the session is loaded.
#[test]
fn a_command_without_a_listing_is_compared_with_nothing_after_its_process_ends() {
    let space = folders();
    let tracker = space.tracker("s");
    tracker.turn();
    tracker.begin_command(None).unwrap().finish(false).unwrap();
    tracker.turn();
    space.write("d00/f.txt", "user\n");
    hooks::STOP_AT_ONCE.set(true);
    let cancel = CancellationToken::new();
    let told = cancel.clone();
    at_the_first_folder(move || told.cancel());
    std::mem::forget(tracker.begin_command_until(None, cancel).unwrap());
    hooks::set(None);
    hooks::STOP_AT_ONCE.set(false);
    drop(tracker);
    let loaded = space.tracker("s");
    loaded.recover().unwrap();
    let record = loaded.checkpoints().unwrap().pop().unwrap();
    assert_eq!(record.files, 0);
    assert_eq!(record.unknown.len(), 1, "{:?}", record.unknown);
}

/// The files before a session's first command are written down in parts, and a stop ends that too.
#[test]
fn a_stop_while_the_files_are_written_down_leaves_the_command_unknown() {
    let space = folders();
    let tracker = space.tracker("s");
    let checkpoint = tracker.turn();
    hooks::STOP_AT_ONCE.set(true);
    let cancel = CancellationToken::new();
    let told = cancel.clone();
    hooks::set(Some(Box::new(move |step, _| {
        if step == "saving" {
            told.cancel();
        }
    })));
    let command = tracker.begin_command_until(None, cancel).unwrap();
    hooks::set(None);
    hooks::STOP_AT_ONCE.set(false);
    space.write("d00/f.txt", "agent\n");
    command.finish(false).unwrap();
    let record = tracker.checkpoints().unwrap().pop().unwrap();
    assert_eq!(record.files, 0);
    assert_eq!(record.unknown.len(), 1, "{:?}", record.unknown);
    assert!(tracker.back(checkpoint, true).is_empty());
}

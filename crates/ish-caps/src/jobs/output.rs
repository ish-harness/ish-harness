//! Reading a background log from a position.
//!
//! A log is `<log>` and, once it was rotated, the file before it, `<log>.1`; older output is gone.
//! A position counts the bytes of the log from its beginning, those that are gone included, so it
//! stays valid while the log rotates. `<log>.pos` makes that possible: it holds the position at
//! which `<log>` begins. While a rotation is under way it holds two, the one before and the one
//! after it, so a reader never takes the file of one for that of the other.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often, and how long apart, a reader looks again while a rotation is under way.
const ROTATION_TRIES: u32 = 40;
const ROTATION_WAIT: Duration = Duration::from_millis(5);

fn beside(log: &Path, suffix: &str) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The positions in `<log>.pos`: none (the log was never rotated), one, or two during a rotation.
fn positions(log: &Path) -> Vec<u64> {
    std::fs::read_to_string(beside(log, ".pos"))
        .map(|text| {
            text.split_whitespace()
                .map_while(|n| n.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(unix)]
fn write_positions(log: &Path, text: &str) {
    let draft = beside(log, ".pos.new");
    if crate::private::write(&draft, text.as_bytes()).is_ok() {
        let _ = std::fs::rename(&draft, beside(log, ".pos"));
    }
}

/// A writer that died while it rotated the log left both positions. The next one says which holds
/// before it opens the log: afterwards the length of the file in place no longer tells.
#[cfg(unix)]
pub(crate) fn settle(log: &Path) {
    if let [begins, next, ..] = positions(log)[..] {
        let length = std::fs::metadata(log).map_or(0, |file| file.len());
        write_positions(log, &format!("{}\n", in_place(begins, next, length)));
    }
}

/// Where the file in place, `length` bytes long, begins when a rotation from `begins` to `next` was
/// cut short: one as long as the file that was to be moved is that file.
fn in_place(begins: u64, next: u64, length: u64) -> u64 {
    if length >= next.saturating_sub(begins) {
        begins
    } else {
        next
    }
}

/// Move the log, `written` bytes long, to `<log>.1` in place of the one there. Its writer has
/// closed it and begins a new one.
#[cfg(unix)]
pub(crate) fn rotate(log: &Path, written: u64) {
    let begins = positions(log).first().copied().unwrap_or(0);
    let next = begins.saturating_add(written);
    write_positions(log, &format!("{begins} {next}\n"));
    let _ = std::fs::rename(log, beside(log, ".1"));
    write_positions(log, &format!("{next}\n"));
}

/// Bytes of a log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogRead {
    pub bytes: Vec<u8>,
    /// The position of the first of `bytes`: the one asked for, or the first that is still kept
    /// (`start` is then greater), or the end of the log (`start` is then smaller).
    pub start: u64,
    /// The position of the first byte that is still kept: more than 0 once some was rotated away.
    pub first: u64,
    /// The position at which the log ends now.
    pub end: u64,
}

/// The kept files of a log, as they stood at one moment.
struct Kept {
    /// `(file, the position it begins at, its length)`, the older first.
    files: Vec<(File, u64, u64)>,
    end: u64,
}

fn open(path: &Path) -> io::Result<Option<(File, u64)>> {
    match File::open(path) {
        Ok(file) => {
            let length = file.metadata()?.len();
            Ok(Some((file, length)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn kept(log: &Path) -> io::Result<Kept> {
    let mut tries = 0;
    loop {
        let before = positions(log);
        let current = open(log)?;
        let previous = open(&beside(log, ".1"))?;
        let settled = before.len() < 2 && positions(log) == before;
        tries += 1;
        if !settled && tries < ROTATION_TRIES {
            std::thread::sleep(ROTATION_WAIT);
            continue;
        }
        let length = current.as_ref().map_or(0, |(_, length)| *length);
        let begins = match before[..] {
            // rotated by a supervisor that kept no positions: they count from what is left
            [] => previous.as_ref().map_or(0, |(_, length)| *length),
            [begins] => begins,
            [begins, next, ..] => in_place(begins, next, length),
        };
        let mut files = Vec::new();
        if let Some((file, length)) = previous {
            if begins >= length {
                files.push((file, begins - length, length));
            }
        }
        files.extend(current.map(|(file, length)| (file, begins, length)));
        return Ok(Kept {
            files,
            end: begins + length,
        });
    }
}

/// The position of the first byte that is still kept: more than 0 once some was rotated away.
pub(crate) fn first_position(log: &Path) -> io::Result<u64> {
    let kept = kept(log)?;
    Ok(kept.files.first().map_or(kept.end, |(_, at, _)| *at))
}

/// Read at most `max` bytes of `log` from `position`. A log that is not there is an empty one: its
/// job has written nothing yet, or its output was removed.
pub fn read_log(log: &Path, position: u64, max: usize) -> io::Result<LogRead> {
    let kept = kept(log)?;
    let first = kept
        .files
        .first()
        .map_or(kept.end, |(_, begins, _)| *begins);
    let start = position.clamp(first, kept.end);
    let mut bytes = Vec::new();
    for (mut file, begins, length) in kept.files {
        let at = start + bytes.len() as u64;
        if at < begins || at >= begins + length || bytes.len() >= max {
            continue;
        }
        file.seek(SeekFrom::Start(at - begins))?;
        let room = (max - bytes.len()) as u64;
        file.take(room.min(begins + length - at))
            .read_to_end(&mut bytes)?;
    }
    Ok(LogRead {
        bytes,
        start,
        first,
        end: kept.end,
    })
}

/// Remove a log with what rotating it left beside it. One that is not there is no error.
pub fn remove_log(log: &Path) -> io::Result<()> {
    for file in [
        log.to_path_buf(),
        beside(log, ".1"),
        beside(log, ".pos"),
        beside(log, ".pos.new"),
    ] {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    match crate::output_mask::CallOutput::of_log(log) {
        Some(call) => call.forget(),
        None => Ok(()),
    }
}

// The log's writer in this process is Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::jobs::fallback::BgLog;

    fn read(log: &Path, position: u64, max: usize) -> (String, u64, u64) {
        let read = read_log(log, position, max).unwrap();
        (String::from_utf8(read.bytes).unwrap(), read.start, read.end)
    }

    #[test]
    fn a_position_stays_valid_while_the_log_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bash-1.log");
        assert_eq!(read(&log, 0, 100), (String::new(), 0, 0));
        let mut writer = BgLog::new(log.clone(), 10);
        writer.write(b"0123456789");
        assert_eq!(read(&log, 0, 100), ("0123456789".into(), 0, 10));
        // over the edge of two files, in one read
        writer.write(b"abcde");
        assert_eq!(read(&log, 7, 100), ("789abcde".into(), 7, 15));
        assert_eq!(read(&log, 7, 5), ("789ab".into(), 7, 15));
        assert_eq!(read(&log, 12, 100), ("cde".into(), 12, 15));
        // the second rotation drops the first ten bytes: the read starts at what is left
        writer.write(b"fghijKLMNO");
        assert_eq!(read(&log, 0, 100), ("abcdefghijKLMNO".into(), 10, 25));
        assert_eq!(read(&log, 20, 100), ("KLMNO".into(), 20, 25));
        // the end, and past it
        assert_eq!(read(&log, 25, 100), (String::new(), 25, 25));
        assert_eq!(read(&log, 99, 100), (String::new(), 25, 25));
    }

    #[test]
    fn a_writer_that_begins_again_goes_on_with_the_positions() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bash-1.log");
        BgLog::new(log.clone(), 4).write(b"0123456789");
        BgLog::new(log.clone(), 4).write(b"abcdef");
        assert_eq!(read(&log, 12, 100), ("cdef".into(), 12, 16));
        assert_eq!(read(&log, 0, 100), ("89abcdef".into(), 8, 16));
    }

    /// A writer killed between the two steps of a rotation leaves both positions: which of them
    /// holds is told by the file in place.
    #[test]
    fn a_rotation_cut_short_is_told_by_the_file_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bash-1.log");
        BgLog::new(log.clone(), 4).write(b"01234567");
        std::fs::write(beside(&log, ".pos"), "4 8\n").unwrap();
        assert_eq!(read(&log, 0, 100), ("01234567".into(), 0, 8));
        std::fs::rename(&log, beside(&log, ".1")).unwrap();
        assert_eq!(read(&log, 0, 100), ("4567".into(), 4, 8));
    }

    /// The writer that comes after one killed in a rotation counts on from where that one was,
    /// whichever step it had reached.
    #[test]
    fn a_writer_after_a_rotation_cut_short_goes_on_with_the_positions() {
        for moved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("bash-1.log");
            BgLog::new(log.clone(), 4).write(b"01234567");
            std::fs::write(beside(&log, ".pos"), "4 8\n").unwrap();
            if moved {
                std::fs::rename(&log, beside(&log, ".1")).unwrap();
            }
            // as long as the file that was moved: only the writer can tell it from that one
            BgLog::new(log.clone(), 4).write(b"89ab");
            assert_eq!(read(&log, 8, 100), ("89ab".into(), 8, 12), "{moved}");
            BgLog::new(log.clone(), 4).write(b"cd");
            assert_eq!(read(&log, 0, 100), ("89abcd".into(), 8, 14), "{moved}");
        }
    }

    /// Reads taken while the log rotates give each byte at its own position.
    #[test]
    fn a_read_during_a_rotation_takes_no_file_for_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bash-1.log");
        let text = |from: u64, to: u64| -> Vec<u8> {
            (from..to).map(|at| b'a' + (at % 23) as u8).collect()
        };
        let writer = {
            let (log, bytes) = (log.clone(), text(0, 20_000));
            std::thread::spawn(move || {
                let mut writer = BgLog::new(log, 64);
                bytes.chunks(7).for_each(|chunk| writer.write(chunk));
            })
        };
        let mut at = 0;
        while at < 20_000 {
            // Asked before the read: what a finished writer wrote is all there for it.
            let done = writer.is_finished();
            let read = read_log(&log, at, 50).unwrap();
            let end = read.start + read.bytes.len() as u64;
            assert_eq!(read.bytes, text(read.start, end), "at {}", read.start);
            assert!(read.start >= at);
            if done && end == at {
                break;
            }
            at = end;
        }
        writer.join().unwrap();
        assert_eq!(at, 20_000);
    }

    #[test]
    fn the_positions_are_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("bash-1.log");
        BgLog::new(log.clone(), 4).write(b"0123456789");
        let mode = std::fs::metadata(beside(&log, ".pos"))
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
}

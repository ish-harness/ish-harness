//! The output of a running `bash` call, shown while it runs.
//!
//! Every launcher writes what the command prints to the call's output file as it comes. A watched
//! call has a reader of that file beside it: the command's pipe, its capture and the final result
//! are not touched, so the command is never slowed or blocked and its result is the same whether
//! or not anyone watches. (Windows' plain launcher writes the file at the end of the call: nothing
//! is shown before that.)
//!
//! What is shown is bounded in rate and in size ([`LiveLimits`]); when the command prints faster,
//! the newest output is shown and the bytes left out are counted. It is valid UTF-8, line ends
//! are `\n`, and secrets are masked as in the result, also one that arrives in pieces
//! ([`StreamRedactor`]).
//!
//! The reader has a thread of its own, so a sink that is slow, stuck or panicking costs the
//! command at most [`LAST_READ`] at its end.

use ish_data_plane::redact::{Redactor, StreamRedactor};
use parking_lot::{Condvar, Mutex};
use regex::Regex;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How long the end of a call waits for the last piece to be read and shown.
pub const LAST_READ: Duration = Duration::from_secs(1);

/// How long the output may stand still before what is held back of it is shown, as far as no
/// secret can begin there: a prompt such as `Password: ` waits for the user, not for more output.
const HELD_FOR: Duration = Duration::from_secs(1);

/// The most read from the file at a time. More waiting than this: the reader skips ahead.
const MAX_READ: u64 = 64 * 1024;
/// How much of the newest output is read after a skip.
const AFTER_SKIP: u64 = 16 * 1024;
/// How much before that place is read (and not shown) to recognise a secret that spans it.
const MIN_OVERLAP: u64 = 4 * 1024;
/// How far back the start of the word is looked for that the place after a skip lies in.
const MAX_WORD: u64 = 1024 * 1024;
/// How much of the text on either side of that start is looked at.
const WORD_SAMPLE: u64 = 256;

/// How often and how much is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveLimits {
    /// The least time between two updates.
    pub interval: Duration,
    /// After this many updates the interval doubles, up to `max_interval`, and so on.
    pub updates_per_interval: u32,
    pub max_interval: Duration,
    /// The most bytes of text in one update.
    pub update_bytes: usize,
    /// The most bytes of text in all updates of one call.
    pub total_bytes: usize,
}

impl Default for LiveLimits {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(200),
            updates_per_interval: 64,
            max_interval: Duration::from_secs(10),
            update_bytes: 8 * 1024,
            total_bytes: 256 * 1024,
        }
    }
}

/// The next piece of a call's output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveUpdate {
    /// Follows the text of the update before it, but for `skipped`.
    pub text: String,
    /// About how many bytes of output were left out before `text`.
    pub skipped: u64,
    /// The last update of this call, though the command goes on: its limit is reached.
    pub limited: bool,
}

/// Takes the updates of one call, in order, on the reader's thread (which has none of the
/// caller's task-locals).
pub trait LiveSink: Send + Sync {
    fn update(&self, update: LiveUpdate);
}

/// Who watches a call.
#[derive(Clone)]
pub struct LiveOutput {
    pub sink: Arc<dyn LiveSink>,
    /// The redactor of the session, which also masks the result.
    pub redactor: Redactor,
    pub limits: LiveLimits,
}

tokio::task_local! {
    static LIVE_OUTPUT: LiveOutput;
}

/// Runs `future` with `live` watching the `bash` call it makes. `None` runs `future` as it is.
pub async fn with_live_output<F: Future>(live: Option<LiveOutput>, future: F) -> F::Output {
    match live {
        Some(live) => LIVE_OUTPUT.scope(live, future).await,
        None => future.await,
    }
}

/// What watches this task's call. A call that goes on in another task takes it along
/// ([`with_live_output`]).
pub fn current() -> Option<LiveOutput> {
    LIVE_OUTPUT.try_with(LiveOutput::clone).ok()
}

/// Start the reader of `path` for whoever watches this task's call, if anyone does.
pub(crate) fn watch(path: &Path) -> Option<Watch> {
    let live = current()?;
    let control = Arc::new(Control::default());
    let (ended_tx, ended) = tokio::sync::oneshot::channel();
    let mut reader = Reader::new(path.to_path_buf(), live, control.clone());
    std::thread::Builder::new()
        .name("ish-live-output".into())
        .spawn(move || {
            // A sink that panics ends the display, not the call.
            let run = std::panic::AssertUnwindSafe(|| reader.run());
            let _ = std::panic::catch_unwind(run);
            let _ = ended_tx.send(());
        })
        .ok()?;
    Some(Watch {
        control,
        ended: Some(ended),
    })
}

/// A call being watched. Dropped (the call was cancelled), it shows nothing more.
pub(crate) struct Watch {
    control: Arc<Control>,
    ended: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl Watch {
    /// The command ended: show the last piece, and wait for that no longer than [`LAST_READ`].
    pub(crate) async fn finish(mut self) {
        self.control.set(Phase::Last);
        if let Some(ended) = self.ended.take() {
            let _ = tokio::time::timeout(LAST_READ, ended).await;
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.control.set(Phase::Stopped);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Running,
    /// The command ended; one more read.
    Last,
    /// Nothing more is shown.
    Stopped,
}

#[derive(Default)]
struct Control {
    phase: Mutex<Phase>,
    changed: Condvar,
}

impl Control {
    fn set(&self, phase: Phase) {
        *self.phase.lock() = phase;
        self.changed.notify_all();
    }

    fn phase(&self) -> Phase {
        *self.phase.lock()
    }

    /// Wait `time`, or until the command ended.
    fn wait(&self, time: Duration) -> Phase {
        let mut phase = self.phase.lock();
        let until = Instant::now() + time;
        while *phase == Phase::Running && !self.changed.wait_until(&mut phase, until).timed_out() {}
        *phase
    }
}

/// Where the text after a skip begins.
#[derive(Clone, Copy)]
struct Resume {
    /// Nothing before this offset of the file is shown.
    from: u64,
    /// The place may lie in a secret whose start was left out: only a new line is shown.
    line_only: bool,
    /// The offset from which the redactor was given the output again.
    fed_from: u64,
}

/// The quotes of the output, read on from where the last look ended.
#[derive(Default)]
struct Quotes {
    upto: u64,
    /// The backslashes right before `upto`: a quote behind an odd number of them closes nothing.
    backslashes: usize,
    /// Where the last `"` and the last `'` before `upto` are.
    last: [Option<u64>; 2],
}

/// Whether `text` ends with what names a secret before the quote that opens its value.
fn names_a_value(text: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    NAME.get_or_init(|| {
        Regex::new(r#"(?i)(?:api[_-]?key|secret|password|token)['"]?\s*[:=]\s*\z"#)
            .expect("a constant pattern")
    })
    .is_match(text)
}

struct Reader {
    path: PathBuf,
    live: LiveOutput,
    control: Arc<Control>,
    redactor: StreamRedactor,
    /// When the command last printed something.
    printed: Instant,
    /// The offset in the file up to which it was read.
    read: u64,
    /// Read bytes that are not decoded yet: an unfinished character, or a `\r` that may belong to
    /// a line end.
    undecoded: Vec<u8>,
    resume: Option<Resume>,
    quotes: Quotes,
    /// Masked text that waits for its update.
    ready: String,
    /// Left out since the last update.
    skipped: u64,
    /// The offset up to which the output was shown, is ready or was counted as skipped; only
    /// meaningful while `resume` is set.
    accounted: u64,
    updates: u32,
    shown: usize,
}

impl Reader {
    fn new(path: PathBuf, live: LiveOutput, control: Arc<Control>) -> Self {
        Self {
            redactor: StreamRedactor::new(&live.redactor),
            path,
            live,
            control,
            printed: Instant::now(),
            read: 0,
            undecoded: Vec::new(),
            resume: None,
            quotes: Quotes::default(),
            ready: String::new(),
            skipped: 0,
            accounted: 0,
            updates: 0,
            shown: 0,
        }
    }

    fn run(&mut self) {
        loop {
            match self.control.wait(self.interval()) {
                Phase::Stopped => return,
                Phase::Running => {
                    self.read_on();
                    if !self.show(false) {
                        return;
                    }
                }
                Phase::Last => {
                    // A command that ended before anything was shown has its result right away.
                    if self.updates > 0 {
                        self.read_on();
                        self.end_of_text();
                        self.show(true);
                    }
                    return;
                }
            }
        }
    }

    fn interval(&self) -> Duration {
        let limits = &self.live.limits;
        let doubled = (self.updates / limits.updates_per_interval.max(1)).min(16);
        (limits.interval * (1 << doubled)).min(limits.max_interval.max(limits.interval))
    }

    /// Read what was printed since the last time, or the newest of it.
    fn read_on(&mut self) {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return; // not there yet
        };
        let Ok(length) = file.metadata().map(|m| m.len()) else {
            return;
        };
        if length.saturating_sub(self.read) > MAX_READ {
            self.skip_to(length - AFTER_SKIP);
        }
        let mut bytes = Vec::new();
        let room = length.saturating_sub(self.read);
        if file.seek(SeekFrom::Start(self.read)).is_err()
            || file.take(room).read_to_end(&mut bytes).is_err()
        {
            return;
        }
        if !bytes.is_empty() {
            self.printed = Instant::now();
        }
        self.take_bytes(&bytes);
        if self.printed.elapsed() >= HELD_FOR && self.resume.is_none() {
            let text = self.redactor.overdue();
            self.ready.push_str(&text);
        }
    }

    /// Go on at `target`. The text just before it is read too: a secret that spans the place is
    /// then recognised, and none of it is shown.
    fn skip_to(&mut self, target: u64) {
        let overlap = MIN_OVERLAP.max(self.redactor.longest_secret() as u64);
        let start = target.saturating_sub(overlap);
        if start <= self.read {
            return; // the overlap reaches back to what was read: nothing to skip
        }
        if self.resume.is_none() {
            let held = self.redactor.held() + self.undecoded.len();
            self.accounted = self.read.saturating_sub(held as u64);
        }
        self.redactor.discard();
        // Older output that still waited would only delay the newest.
        self.skipped += std::mem::take(&mut self.ready).len() as u64;
        self.undecoded.clear();
        self.read = start;
        self.resume = Some(Resume {
            from: target,
            line_only: false,
            fed_from: start,
        });
    }

    /// Whether `place` lies in the quoted value of a named secret (`token="..."`) that opened before `fed_from`, so
    /// the redactor did not see it open. Such a value may be longer than anything that is read again.
    fn in_an_open_value(&mut self, place: u64, fed_from: u64) -> bool {
        let Some(mut file) = self.look_for_quotes(place) else {
            return true; // what cannot be read may hold a secret
        };
        // A value goes on to the quote of its kind: each kind is looked at by itself.
        let opened = self.quotes.last.into_iter().flatten();
        opened.filter(|at| *at < fed_from).any(|at| {
            let from = at.saturating_sub(WORD_SAMPLE);
            let mut before = Vec::new();
            file.seek(SeekFrom::Start(from))
                .and_then(|_| (&mut file).take(at - from).read_to_end(&mut before))
                .map_or(true, |_| names_a_value(&String::from_utf8_lossy(&before)))
        })
    }

    /// Note the quotes up to `place`. None when the output cannot be read.
    fn look_for_quotes(&mut self, place: u64) -> Option<std::fs::File> {
        if place < self.quotes.upto {
            self.quotes = Quotes::default();
        }
        let mut file = std::fs::File::open(&self.path).ok()?;
        file.seek(SeekFrom::Start(self.quotes.upto)).ok()?;
        let mut chunk = Vec::new();
        while self.quotes.upto < place {
            chunk.clear();
            let size = MAX_READ.min(place - self.quotes.upto);
            (&mut file).take(size).read_to_end(&mut chunk).ok()?;
            if chunk.is_empty() {
                return None;
            }
            for (at, byte) in (self.quotes.upto..).zip(&chunk) {
                if matches!(byte, b'"' | b'\'') && self.quotes.backslashes.is_multiple_of(2) {
                    self.quotes.last[usize::from(*byte == b'\'')] = Some(at);
                }
                self.quotes.backslashes = match byte {
                    b'\\' => self.quotes.backslashes + 1,
                    _ => 0,
                };
            }
            self.quotes.upto += chunk.len() as u64;
        }
        Some(file)
    }

    /// Whether the word that `place` lies in is a secret or may be one, seen from where the word starts: a
    /// token is known by what stands before it, which a skip leaves out.
    fn in_a_secret(&self, place: u64) -> bool {
        self.word_at(place).is_none_or(|(sample, word)| {
            let mut redactor = StreamRedactor::new(&self.live.redactor);
            let mut masked = redactor.push(&sample);
            masked.push_str(&redactor.finish());
            !masked.ends_with(&sample[word..])
        })
    }

    /// The text around the start of the word that `place` lies in, and where in it the word starts. None when
    /// that start is not found.
    fn word_at(&self, place: u64) -> Option<(String, usize)> {
        let mut file = std::fs::File::open(&self.path).ok()?;
        let mut bytes_of = |from: u64, to: u64| -> Option<Vec<u8>> {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(from)).ok()?;
            (&mut file).take(to - from).read_to_end(&mut bytes).ok()?;
            Some(bytes)
        };
        let mut end = place;
        let start = loop {
            let from = end.saturating_sub(MAX_READ);
            let chunk = bytes_of(from, end)?;
            if let Some(at) = chunk.iter().rposition(u8::is_ascii_whitespace) {
                break from + at as u64 + 1;
            }
            if from == 0 {
                break 0;
            }
            if place - from >= MAX_WORD {
                return None;
            }
            end = from;
        };
        let before = bytes_of(start.saturating_sub(WORD_SAMPLE), start)?;
        let before = String::from_utf8_lossy(&before);
        let word = bytes_of(start, start + WORD_SAMPLE)?;
        let at = before.len();
        Some((before.into_owned() + &String::from_utf8_lossy(&word), at))
    }

    fn take_bytes(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        // After a skip, the output goes on at the first line that starts behind the place. Where none does, it
        // goes on at the place itself: a command may never end its line. Not so inside what may be a secret.
        while let Some(mut resume) = self.resume {
            let line = rest.iter().position(|b| *b == b'\n').map(|at| at + 1);
            let before = resume.from.saturating_sub(self.read);
            let take = match line {
                Some(end) => end,
                None if rest.len() as u64 >= before && !resume.line_only => {
                    if self.in_a_secret(resume.from)
                        || self.in_an_open_value(resume.from, resume.fed_from)
                    {
                        resume.line_only = true;
                        self.resume = Some(resume);
                        break;
                    }
                    before as usize
                }
                None => break,
            };
            // A line that ends inside a value of a secret is no place to go on at either.
            let place = self.read + take as u64;
            let inside = line.is_some()
                && place >= resume.from
                && self.in_an_open_value(place, resume.fed_from);
            let (unshown, next) = rest.split_at(take);
            self.read += take as u64;
            let text = self.decode(unshown);
            let _ = self.redactor.push(&text);
            rest = next;
            let held = self.redactor.held();
            if inside {
                resume.line_only = true;
                self.resume = Some(resume);
            } else if line.is_none() || (self.read >= resume.from && held == 0) {
                // What the redactor still holds is shown later, masked as one with what follows.
                let waiting = (held + self.undecoded.len()) as u64;
                self.skipped += self.read.saturating_sub(self.accounted + waiting);
                self.resume = None;
            }
        }
        self.read += rest.len() as u64;
        let text = self.decode(rest);
        let text = self.redactor.push(&text);
        if self.resume.is_none() {
            self.ready.push_str(&text);
        }
        // More than a few updates' worth: the oldest of it gives way.
        self.keep_newest(4 * self.live.limits.update_bytes);
    }

    /// The bytes as text. An unfinished character at the end waits for the next bytes.
    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut all = std::mem::take(&mut self.undecoded);
        all.extend_from_slice(bytes);
        let mut end = all.len();
        // The last character starts at most 3 bytes before the end when it is unfinished.
        for back in 1..=all.len().min(3) {
            let byte = all[all.len() - back];
            if byte & 0b1100_0000 == 0b1000_0000 {
                continue;
            }
            let size = match byte {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 1,
            };
            if size > back {
                end = all.len() - back;
            }
            break;
        }
        if end == all.len() && all.last() == Some(&b'\r') {
            end -= 1;
        }
        self.undecoded = all.split_off(end);
        String::from_utf8_lossy(&all).replace("\r\n", "\n")
    }

    /// Nothing more comes: what was held back is masked as it is.
    fn end_of_text(&mut self) {
        if self.resume.is_some() {
            return;
        }
        let rest = std::mem::take(&mut self.undecoded);
        let text = self.redactor.push(&String::from_utf8_lossy(&rest));
        self.ready.push_str(&text);
        let text = self.redactor.finish();
        self.ready.push_str(&text);
        self.keep_newest(self.live.limits.update_bytes);
    }

    fn keep_newest(&mut self, bytes: usize) {
        if self.ready.len() > bytes {
            let cut = boundary_from(&self.ready, self.ready.len() - bytes);
            self.ready.drain(..cut);
            self.skipped += cut as u64;
        }
    }

    /// Send the next update, if there is one. False when it was the last.
    fn show(&mut self, last: bool) -> bool {
        let limits = self.live.limits;
        let room = limits.total_bytes.saturating_sub(self.shown);
        let stopped = self.redactor.is_stopped();
        let size = self.ready.len().min(limits.update_bytes);
        let limited = size > room || (stopped && size == self.ready.len());
        if size == 0 && !limited {
            return true;
        }
        let end = boundary_to(&self.ready, size.min(room));
        let rest = self.ready.split_off(end);
        let text = std::mem::replace(&mut self.ready, rest);
        self.shown += text.len();
        self.updates += 1;
        let update = LiveUpdate {
            text,
            skipped: std::mem::take(&mut self.skipped),
            limited: limited && !last,
        };
        if self.control.phase() == Phase::Stopped {
            return false;
        }
        self.live.sink.update(update);
        !limited
    }
}

/// The last character boundary at or before `at`.
fn boundary_to(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The first character boundary at or after `at`.
fn boundary_from(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[derive(Default)]
    struct Seen(Mutex<Vec<LiveUpdate>>);

    impl LiveSink for Seen {
        fn update(&self, update: LiveUpdate) {
            self.0.lock().push(update);
        }
    }

    const SECRET: &str = "correct-horse-battery";
    const TWO_LINES: &str = "key-part-one\nkey-part-two";

    /// A reader driven by hand over a file that grows by hand.
    struct Bench {
        reader: Reader,
        seen: Arc<Seen>,
        file: std::fs::File,
        _dir: tempfile::TempDir,
    }

    impl Bench {
        fn new(limits: LiveLimits) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("out");
            let file = std::fs::File::create(&path).unwrap();
            let seen = Arc::new(Seen::default());
            let live = LiveOutput {
                sink: seen.clone(),
                redactor: Redactor::new([SECRET.into(), TWO_LINES.into()]),
                limits,
            };
            Self {
                reader: Reader::new(path, live, Arc::default()),
                seen,
                file,
                _dir: dir,
            }
        }

        fn print(&mut self, bytes: &[u8]) {
            self.file.write_all(bytes).unwrap();
        }

        /// One tick; what it showed.
        fn tick(&mut self) -> Option<LiveUpdate> {
            let before = self.seen.0.lock().len();
            self.reader.read_on();
            self.reader.show(false);
            self.seen.0.lock().get(before).cloned()
        }

        fn end(&mut self) -> Option<LiveUpdate> {
            let before = self.seen.0.lock().len();
            self.reader.read_on();
            self.reader.end_of_text();
            self.reader.show(true);
            self.seen.0.lock().get(before).cloned()
        }
    }

    fn text(update: Option<LiveUpdate>) -> String {
        update.map(|u| u.text).unwrap_or_default()
    }

    #[test]
    fn a_character_and_a_line_end_split_over_two_reads_arrive_whole() {
        for sample in ["ä", "€", "😀"] {
            for cut in 1..sample.len() {
                let mut bench = Bench::new(LiveLimits::default());
                bench.print(b"x");
                bench.print(&sample.as_bytes()[..cut]);
                assert_eq!(text(bench.tick()), "x");
                bench.print(&sample.as_bytes()[cut..]);
                assert_eq!(text(bench.tick()), sample);
            }
        }
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(b"one\r");
        assert_eq!(text(bench.tick()), "one");
        bench.print(b"\ntwo\xff\n");
        assert_eq!(text(bench.tick()), "\ntwo\u{fffd}\n");
        // One that never ends is shown as what it is.
        bench.print(b"\xe2\x82");
        assert_eq!(bench.tick(), None);
        assert_eq!(text(bench.end()), "\u{fffd}");
    }

    #[test]
    fn a_secret_split_over_two_reads_is_never_shown_in_part() {
        for cut in 1..SECRET.len() {
            let mut bench = Bench::new(LiveLimits::default());
            bench.print(format!("key {}", &SECRET[..cut]).as_bytes());
            assert_eq!(text(bench.tick()), "key ");
            bench.print(format!("{} end\n", &SECRET[cut..]).as_bytes());
            let rest = text(bench.tick());
            assert_eq!(rest, "[redacted] end\n");
        }
    }

    #[test]
    fn output_without_a_line_end_goes_on_after_a_skip_and_its_tail_is_shown() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(b"start\n");
        assert_eq!(text(bench.tick()), "start\n");
        bench.print(&b"a".repeat(100_000));
        let first = bench.tick().unwrap();
        assert!(first.skipped > 0 && !first.text.is_empty(), "{first:?}");
        assert!(first.text.bytes().all(|b| b == b'a'));
        let mut shown = first.text.len() as u64 + first.skipped;
        while let Some(update) = bench.tick() {
            shown += update.text.len() as u64 + update.skipped;
        }
        // a last letter that may begin a name or a token (`api_key`, `ghp_`) waits for what follows
        assert_eq!(shown, 99_999);
        bench.print(b"\rworking");
        assert_eq!(text(bench.tick()), "a\rworkin");
        bench.print(b"\rdone");
        assert_eq!(text(bench.end()), "g\rdone");
    }

    #[test]
    fn a_secret_at_the_place_a_skip_goes_on_in_a_line_is_masked() {
        for shift in 0..SECRET.len() {
            let mut bench = Bench::new(LiveLimits {
                update_bytes: 64 * 1024,
                ..LiveLimits::default()
            });
            // `length - AFTER_SKIP` is `shift` bytes into the secret, and no line ends.
            let rest = ".".repeat(AFTER_SKIP as usize + shift - SECRET.len());
            bench.print(format!("{}{SECRET}{rest}", "b".repeat(200_000)).as_bytes());
            let mut out = text(bench.tick());
            out += &text(bench.end());
            assert!(out.ends_with(&rest), "{shift}");
            let left = out.replace("[redacted]", "");
            assert!(left.bytes().all(|b| b == b'.'), "{shift}: {out:.60}");
        }
    }

    #[test]
    fn a_command_that_prints_faster_shows_its_newest_output_and_counts_the_rest() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(b"start\n");
        assert_eq!(text(bench.tick()), "start\n");
        let line = |n: usize| format!("line {n:06} of the output\n");
        let all: String = (0..20_000).map(line).collect();
        bench.print(all.as_bytes());
        let mut shown = 0;
        let mut skipped = 0;
        let mut out = String::new();
        while let Some(update) = bench.tick() {
            assert!(update.text.len() <= LiveLimits::default().update_bytes);
            shown += update.text.len();
            skipped += update.skipped;
            out += &update.text;
        }
        assert!(out.starts_with("line ") && out.ends_with(&line(19_999)));
        assert!(all.ends_with(&out), "one piece of the output, its end");
        assert!(skipped > 0);
        assert_eq!(shown + skipped as usize, all.len());
    }

    /// The place a skip goes on at lies at every offset of a secret, also of one with a line
    /// end in it.
    #[test]
    fn a_secret_at_the_place_a_skip_goes_on_is_not_shown_in_part() {
        for secret in [SECRET, TWO_LINES] {
            for shift in 0..secret.len() {
                let mut bench = Bench::new(LiveLimits {
                    update_bytes: 64 * 1024,
                    ..LiveLimits::default()
                });
                let before = "b".repeat(200_000);
                // `length - AFTER_SKIP` is `shift` bytes into the secret.
                let size = AFTER_SKIP as usize + shift - secret.len();
                let rest = &"\n.".repeat(size)[..size];
                bench.print(format!("{before}{secret}{rest}").as_bytes());
                let shown = text(bench.tick()) + &text(bench.end());
                assert!(shown.len() > 1000);
                assert!(shown.chars().all(|c| c == '.' || c == '\n'), "{shift}");
            }
        }
    }

    /// A token longer than the overlap, found only by its form: its end alone has none.
    #[test]
    fn the_end_of_an_endless_token_is_not_shown_after_a_skip() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(format!("Bearer {}\nafter\n", "x".repeat(200_000)).as_bytes());
        assert_eq!(text(bench.tick()), "after\n");
        bench.print(b"Bearer ");
        bench.tick();
        bench.print("y".repeat(200_000).as_bytes());
        assert_eq!(bench.tick(), None);
        assert_eq!(bench.end(), None);
        // also when the reader never saw what the token begins with
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(b"start\n");
        assert_eq!(text(bench.tick()), "start\n");
        bench.print(format!("Bearer {}", "y".repeat(200_000)).as_bytes());
        assert_eq!(bench.tick(), None);
        assert_eq!(bench.end(), None);
    }

    /// Every update of the output printed in `pieces`, read after each of them.
    fn shown_of(pieces: &[&str]) -> String {
        let mut bench = Bench::new(LiveLimits {
            update_bytes: 64 * 1024,
            ..LiveLimits::default()
        });
        let mut shown = String::new();
        for piece in pieces {
            bench.print(piece.as_bytes());
            shown += &text(bench.tick());
        }
        shown + &text(bench.end())
    }

    #[test]
    fn a_long_value_of_a_named_secret_is_not_shown_in_part() {
        let run = "Q".repeat(100_000);
        let words = "QQ QQ ".repeat(2_000);
        let lines = "QQ QQ\n".repeat(20_000);
        for output in [
            format!(r#"{{"token":"{run}"}}"#),
            format!(r#"password="{words}""#),
            format!("secret = '{run}'"),
            // An escaped quote and a quote of the other kind close nothing.
            format!(r#"api_key: "abcdefgh\"{run}""#),
            format!(r#"password="don't {run}""#),
            format!(r#"secret = 'say "{run}'"#),
            // A value that goes on over many lines.
            format!(r#"password: "{lines}""#),
        ] {
            assert!(!shown_of(&[&output]).contains('Q'), "{}", &output[..20]);
            // Printed in several pieces, each read on its own.
            let pieces: Vec<&str> = output
                .as_bytes()
                .chunks(30_000)
                .map(|piece| std::str::from_utf8(piece).unwrap())
                .collect();
            assert!(!shown_of(&pieces).contains('Q'), "{}", &output[..20]);
        }
        // Once the value is closed, the lines after it appear.
        let start = format!("{{\"token\":\"{run}");
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(start.as_bytes());
        assert_eq!(bench.tick(), None);
        bench.print(format!("{run}\"}}\ndone\n").as_bytes());
        assert_eq!(text(bench.tick()), "done\n");
    }

    #[test]
    fn long_output_that_names_no_secret_appears_as_it_is_printed() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(format!(r#"{{"data":"{}"#, "Q".repeat(100_000)).as_bytes());
        assert!(text(bench.tick()).ends_with("QQQQ"));
        bench.print("R".repeat(100_000).as_bytes());
        assert!(text(bench.tick()).ends_with("RRRR"));
    }

    #[test]
    fn a_call_shows_no_more_than_its_total_and_says_so_once() {
        let mut bench = Bench::new(LiveLimits {
            update_bytes: 10,
            total_bytes: 25,
            ..LiveLimits::default()
        });
        bench.print("0123456789".repeat(4).as_bytes());
        for _ in 0..2 {
            assert!(!bench.tick().unwrap().limited);
        }
        let last = bench.tick().unwrap();
        assert_eq!((last.text.as_str(), last.limited), ("01234", true));
        assert_eq!(bench.reader.shown, 25);
    }

    #[test]
    fn output_that_may_be_one_endless_secret_ends_the_display() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(b"token = \"");
        bench.tick();
        let mut updates = Vec::new();
        for _ in 0..3 {
            bench.print("v ".repeat(15_000).as_bytes());
            updates.extend(bench.tick());
        }
        assert_eq!(
            updates,
            [LiveUpdate {
                limited: true,
                ..LiveUpdate::default()
            }]
        );
    }

    #[test]
    fn a_prompt_that_waits_is_shown_after_a_second_and_the_secret_behind_it_never() {
        let mut bench = Bench::new(LiveLimits::default());
        bench.print(format!("Password: {}", &SECRET[..7]).as_bytes());
        assert_eq!(bench.tick(), None, "more may come");
        bench.reader.printed = Instant::now() - HELD_FOR;
        assert_eq!(text(bench.tick()), "Password: ");
        assert_eq!(bench.tick(), None, "once");
        bench.print(format!("{}\n", &SECRET[7..]).as_bytes());
        assert_eq!(text(bench.tick()), "[redacted]\n");
        bench.print(b"token = '");
        bench.tick();
        bench.reader.printed = Instant::now() - HELD_FOR;
        assert_eq!(text(bench.tick()), "token = '");
        bench.print(b"some words' end\n");
        assert_eq!(text(bench.tick()), "[redacted]' end\n");
    }

    #[test]
    fn updates_come_slower_the_longer_a_call_runs() {
        let mut bench = Bench::new(LiveLimits::default());
        let mut waits = Vec::new();
        for updates in [0, 63, 64, 128, 64 * 5, 64 * 6, 1_000_000] {
            bench.reader.updates = updates;
            waits.push(bench.reader.interval().as_millis());
        }
        assert_eq!(waits, [200, 200, 400, 800, 6400, 10_000, 10_000]);
    }
}

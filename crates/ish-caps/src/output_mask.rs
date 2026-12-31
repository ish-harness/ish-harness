//! Masking the output files of commands where they lie.
//!
//! While a command writes, its output files hold what it wrote. Once nobody writes them any more,
//! every secret in them is overwritten with `*`, one for each byte, so that positions in them stay
//! valid. The rules are those of tool results ([`Redactor::mask_in_place`]).
//!
//! **Which files.** What one call wrote is one text: its output file (`bash-<id>.out`), then its
//! background log (`jobs/bash-<id>.log`) with the file kept when that was rotated (`.log.1`). They
//! are looked at together, so a secret that begins in one and ends in the next is found. The
//! output file is masked when the call returns, and once more with the log when the last job of
//! the call has ended.
//!
//! **Written files are left alone.** Whoever writes an output file keeps a shared lock on it (on
//! Windows, has it open for writing), and the system lets go of that however the process ends.
//! A file is changed only under the exclusive lock, which is never waited for. During a rotation
//! the old file is let go only after the new one is held, so a log that is written always shows it.
//!
//! **A crash half-way.** Half a secret is not found again. The places to overwrite are therefore
//! written to a file of their own first (`.<call>.mask`: offsets, never text). A pass that finds
//! such a file finishes that work before it looks for more, so it ends where the first one would.
//!
//! **The mark.** `.ish-masked` in the folder has a line for each masked file: with which secrets
//! ([`Reach`]), how long it was, and its name. A file that is marked is not read again.
//!
//! In a text longer than [`WINDOW`], a secret known only by its form is found when it is at most
//! [`OVERLAP`] long.

use crate::private::Held;
use ish_data_plane::redact::Redactor;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const MARKS: &str = ".ish-masked";
const WINDOW: usize = 8 << 20;
pub const OVERLAP: usize = 1 << 20;
/// Secrets known by their form that are remembered from one part of a long text to the others.
const MAX_FOUND: usize = 4096;

/// Which secrets a file was masked with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// Those known by their form.
    Forms,
    /// Also those the session knows, or the run.
    Session,
}

impl Reach {
    fn letter(self) -> &'static str {
        match self {
            Reach::Forms => "f",
            Reach::Session => "s",
        }
    }
}

/// A masker, with what it knows.
#[derive(Debug, Clone)]
pub(crate) struct OutputMasker {
    pub masker: Arc<Redactor>,
    pub reach: Reach,
}

impl Default for OutputMasker {
    /// One that knows secrets by their form alone.
    fn default() -> Self {
        Self {
            masker: Default::default(),
            reach: Reach::Forms,
        }
    }
}

/// What became of a masking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Masked {
    /// The files are masked, now or before, or there are none.
    Done,
    /// A living process writes one of them: nothing was changed.
    Written,
    /// Another masking, which may know fewer secrets, has had one of them for long: nothing was changed.
    Busy,
}

/// A digest of the values a masker knows. It is kept in memory only, never written: a mark on disk
/// says how far a file was looked at, nothing of which secrets were known, so that no file holds
/// anything a secret could be guessed from. A masker that knows values therefore trusts a mark only
/// when this process masked the file with the same values; another process reads the file again.
type Knowledge = [u8; 32];

/// Of each file this process masked: its length then, and what was known each time. A file leaves it when it
/// is removed ([`CallOutput::forget`], [`forget_removed`]); one that is not in it is read again.
static MASKED: parking_lot::Mutex<BTreeMap<PathBuf, (u64, Vec<Knowledge>)>> =
    parking_lot::const_mutex(BTreeMap::new());

/// `None` for a masker that knows no values: the forms of secrets are what every mark stands for.
fn knowledge(masker: &Redactor) -> Option<Knowledge> {
    let known = masker.known();
    let mut digest = Sha256::new();
    for value in &known {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value);
    }
    (!known.is_empty()).then(|| digest.finalize().into())
}

/// `marked` says that the file had its mark: what it was masked with before holds still.
fn record_masked(path: &Path, length: u64, knows: Knowledge, marked: bool) {
    let mut masked = MASKED.lock();
    // Removed meanwhile: whoever removed it may have looked here already.
    if is_gone(path) {
        return;
    }
    let entry = masked.entry(path.to_path_buf()).or_default();
    if !marked || entry.0 != length {
        *entry = (length, Vec::new());
    }
    if !entry.1.contains(&knows) {
        entry.1.push(knows);
    }
}

fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// A folder of output files was removed: forget what was masked in the files that are no longer there.
pub(crate) fn forget_removed() {
    MASKED.lock().retain(|path, _| !is_gone(path));
}

/// The files of one call, by what they are.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CallOutput {
    /// The folder that keeps the marks.
    folder: PathBuf,
    /// The call's name in it, `bash-<id>`.
    name: String,
    /// The files in the order of their text: names in `folder`, with `/` between folders.
    files: [Option<String>; 3],
}

const OUT: usize = 0;
const OLD: usize = 1;
const LOG: usize = 2;
/// What a file is called in the note of places to overwrite.
const PARTS: [&str; 3] = ["out", "old", "log"];

impl CallOutput {
    /// The call whose background log is `log`.
    pub fn of_log(log: &Path) -> Option<Self> {
        let file = log.file_name()?.to_str()?;
        let name = file.strip_suffix(".log")?;
        let parent = log.parent()?;
        let (folder, prefix, out) = match (parent.file_name(), parent.parent()) {
            (Some(jobs), Some(folder)) if jobs == "jobs" => {
                (folder, "jobs/", Some(format!("{name}.out")))
            }
            _ => (parent, "", None),
        };
        Some(Self {
            folder: folder.to_path_buf(),
            name: name.to_string(),
            files: [
                out,
                Some(format!("{prefix}{file}.1")),
                Some(format!("{prefix}{file}")),
            ],
        })
    }

    /// The call, or the tool result, whose output file is `out`.
    pub fn of_out(out: &Path) -> Option<Self> {
        let name = out.file_name()?.to_str()?.strip_suffix(".out")?;
        Self::of_log(&out.parent()?.join("jobs").join(format!("{name}.log")))
    }

    /// The output file alone, without the log.
    fn out_alone(&self) -> Self {
        let mut alone = self.clone();
        alone.files[OLD] = None;
        alone.files[LOG] = None;
        alone
    }

    fn path(&self, part: usize) -> Option<PathBuf> {
        let name = self.files[part].as_ref()?;
        Some(name.split('/').fold(self.folder.clone(), |p, n| p.join(n)))
    }

    /// The places still to be overwritten, while a masking is under way.
    pub(crate) fn note(&self) -> PathBuf {
        self.folder.join(format!(".{}.mask", self.name))
    }

    /// The call's files were removed: forget what is noted about them.
    pub(crate) fn forget(&self) -> io::Result<()> {
        {
            let mut masked = MASKED.lock();
            for path in [OUT, OLD, LOG]
                .into_iter()
                .filter_map(|part| self.path(part))
            {
                masked.remove(&path);
            }
        }
        for left in [self.note(), self.draft()] {
            match fs::remove_file(left) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        rewrite_marks(&self.folder, |name| {
            !self.files.iter().flatten().any(|file| name == file)
        })
    }

    fn draft(&self) -> PathBuf {
        self.folder.join(format!(".{}.mask.new", self.name))
    }

    /// Mask the files with `masker`, whose secrets are `reach`, unless one of them is written.
    pub fn mask(&self, masker: &Redactor, reach: Reach) -> io::Result<Masked> {
        self.mask_by(masker, reach, Instant::now() + OTHER_MASKING)
    }

    /// [`Self::mask`], which waits for other maskings of the files until `deadline`.
    fn mask_by(&self, masker: &Redactor, reach: Reach, deadline: Instant) -> io::Result<Masked> {
        let marks = Marks::read(&self.folder);
        self.mask_marked(masker, reach, &marks, deadline, Trust::Process)
    }

    /// Whether the folder of the logs is one, not a link that leads elsewhere.
    fn has_real_jobs(&self) -> bool {
        let nested = |file: &String| file.starts_with("jobs/");
        !self.files.iter().flatten().any(nested)
            || match fs::symlink_metadata(self.folder.join("jobs")) {
                Ok(meta) => meta.is_dir(),
                Err(error) => error.kind() == io::ErrorKind::NotFound,
            }
    }

    fn mask_marked(
        &self,
        masker: &Redactor,
        reach: Reach,
        marks: &Marks,
        deadline: Instant,
        trust: Trust,
    ) -> io::Result<Masked> {
        if !self.has_real_jobs() {
            let alone = self.out_alone();
            return alone.mask_marked(masker, reach, marks, deadline, trust);
        }
        // Looked at before the file is read: what is learnt meanwhile is not counted as applied.
        let knows = knowledge(masker);
        let marked = self.is_marked(reach, marks)?;
        if marked && (trust == Trust::Marks || knows.is_none_or(|knows| self.was_masked(knows))) {
            return Ok(Masked::Done);
        }
        let mut parts = Vec::new();
        for part in [OUT, OLD, LOG] {
            let Some(path) = self.path(part) else {
                continue;
            };
            match take(&path, deadline)? {
                Taken::Missing => {}
                Taken::Written => return Ok(Masked::Written),
                Taken::Busy => return Ok(Masked::Busy),
                Taken::File(file, length) => parts.push(Part {
                    part,
                    path,
                    file,
                    length,
                }),
            }
        }
        // A rotation between two of the looks above moved a file: its writer lives.
        for part in [OUT, OLD, LOG] {
            let Some(path) = self.path(part) else {
                continue;
            };
            let held = parts.iter().find(|held| held.part == part);
            if !in_place(held.map(|held| &*held.file), &path) {
                return Ok(Masked::Written);
            }
        }
        #[cfg(test)]
        tests::files_taken(&self.folder);
        if !self.finish_noted(&mut parts)? {
            return Ok(Masked::Written);
        }
        let lost = parts.iter().position(|part| part.part != OUT).filter(|_| {
            self.path(LOG)
                .is_some_and(|log| crate::jobs::output::first_position(&log).unwrap_or(0) > 0)
        });
        let places = secrets_in(&mut parts, lost, masker, WINDOW, OVERLAP)?;
        if !places.is_empty() {
            self.write_note(&parts, &places)?;
            overwrite(&mut parts, &places)?;
            fs::remove_file(self.note())?;
        }
        if let Some(knows) = knows {
            for part in &parts {
                record_masked(&part.path, part.length, knows, marked);
            }
        }
        let mut lines = String::new();
        for part in &parts {
            owner_only(&part.file);
            let name = self.files[part.part].as_deref().unwrap_or_default();
            if marks.files.get(name) != Some(&(reach, part.length)) {
                lines.push_str(&format!("{} {} {name}\n", reach.letter(), part.length));
            }
        }
        if !lines.is_empty() {
            let added = crate::private::append_file(&self.folder.join(MARKS))?;
            Held(added).write_all(lines.as_bytes())?;
            if marks.repeat() {
                rewrite_marks(&self.folder, |_| true)?;
            }
            // Removed meanwhile, by one that looked for marks before these were written.
            let gone = |name: &str| {
                let lost = |part: &Part| !in_place(Some(&part.file), &part.path);
                let is = |part: &Part| self.files[part.part].as_deref() == Some(name);
                parts.iter().any(|part| is(part) && lost(part))
            };
            if (self.files.iter().flatten()).any(|name| gone(name)) {
                rewrite_marks(&self.folder, |name| !gone(name))?;
            }
        }
        Ok(Masked::Done)
    }

    /// Whether this process masked every file there is, as long as it is now, with `knows`.
    fn was_masked(&self, knows: Knowledge) -> bool {
        let masked = MASKED.lock();
        let mut paths = [OUT, OLD, LOG]
            .into_iter()
            .filter_map(|part| self.path(part));
        paths.all(|path| match fs::symlink_metadata(&path) {
            Ok(meta) => masked
                .get(&path)
                .is_some_and(|(length, all)| *length == meta.len() && all.contains(&knows)),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        })
    }

    /// Whether every file there is was masked with at least `reach` and is as long as it was then.
    fn is_marked(&self, reach: Reach, marks: &Marks) -> io::Result<bool> {
        for part in [OUT, OLD, LOG] {
            let (Some(path), Some(name)) = (self.path(part), &self.files[part]) else {
                continue;
            };
            match fs::symlink_metadata(&path) {
                Ok(meta) if marks.has(name, reach, meta.len()) => {}
                Ok(_) => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    fn write_note(&self, parts: &[Part], places: &[Place]) -> io::Result<()> {
        let mut text = String::new();
        for place in places {
            let part = PARTS[parts[place.part].part];
            text.push_str(&format!("{part} {} {}\n", place.from, place.to));
        }
        text.push_str("end\n");
        let mut draft = crate::private::create_file(&self.draft())?;
        draft.write_all(text.as_bytes())?;
        // On the disk before the first secret is touched.
        draft.sync_all()?;
        drop(draft);
        ish_data_plane::paths::replace_file(&self.draft(), &self.note())?;
        #[cfg(unix)]
        File::open(&self.folder)?.sync_all()?;
        Ok(())
    }

    /// Do what a masking that was cut short had still to do. `false`: it needs a file that is not
    /// among `parts`.
    fn finish_noted(&self, parts: &mut [Part]) -> io::Result<bool> {
        let text = match fs::read_to_string(self.note()) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        let mut places = Vec::new();
        for line in text.lines().filter(|line| *line != "end") {
            let mut words = line.split(' ');
            let place = (|| {
                let name = words.next()?;
                let part = PARTS.iter().position(|part| *part == name)?;
                Some((
                    part,
                    words.next()?.parse().ok()?,
                    words.next()?.parse().ok()?,
                ))
            })();
            let Some((part, from, to)) = place else {
                continue;
            };
            match parts.iter().position(|held| held.part == part) {
                Some(part) => places.push(Place { part, from, to }),
                None if self.path(part).is_some() => {} // removed meanwhile
                None => return Ok(false),
            }
        }
        overwrite(parts, &places)?;
        fs::remove_file(self.note())?;
        Ok(true)
    }

    /// [`Self::mask`] on a thread of its own, as soon as the last writer has let go, which its
    /// process does moments after the job was seen to end. The end of the run `run` waits for it for a
    /// while ([`run_masked`]).
    pub(crate) fn mask_when_ended(self, by: OutputMasker, run: Option<String>) {
        let pending = run.map(Pending::new);
        let work = move || {
            let _pending = pending;
            self.mask_until(&by, WRITER_WAITS, (OTHER_MASKING, OTHERS_WAIT));
        };
        let _ = std::thread::Builder::new()
            .name("ish-output-mask".into())
            .spawn(work);
    }

    /// Mask the files once nobody writes them, for `writer` at most; the next host that opens its store
    /// does it otherwise. A file that another masking has is waited for in steps of `other`, for `others` in
    /// all: when that is done the secrets only this one knows are still in the file.
    fn mask_until(
        &self,
        by: &OutputMasker,
        writer: Duration,
        (other, others): (Duration, Duration),
    ) {
        let began = Instant::now();
        let mut deadline = Instant::now() + writer;
        let mut wait = Duration::from_millis(5);
        loop {
            match self.mask_by(&by.masker, by.reach, Instant::now() + other) {
                Ok(Masked::Written) if Instant::now() < deadline => {}
                Ok(Masked::Busy) if began.elapsed() < others => deadline = Instant::now() + writer,
                _ => return,
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(500));
        }
    }
}

/// How long a masking waits for a process that still writes.
const WRITER_WAITS: Duration = Duration::from_secs(60);

/// How long a masking waits for others in all: far longer than any takes, so that only a process that hangs
/// with a file is given up.
const OTHERS_WAIT: Duration = Duration::from_secs(60 * 60);

/// The maskings under way of each run, by its id.
static PENDING: parking_lot::Mutex<BTreeMap<String, usize>> =
    parking_lot::const_mutex(BTreeMap::new());

/// A masking of the run it names, until it is dropped.
struct Pending(String);

impl Pending {
    fn new(run: String) -> Self {
        *PENDING.lock().entry(run.clone()).or_default() += 1;
        Self(run)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut pending = PENDING.lock();
        if let Some(count) = pending.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.0);
            }
        }
    }
}

/// How long the end of a run waits at most for the maskings of its output files.
const RUN_WAITS: Duration = Duration::from_secs(2);

/// Wait until the output files of run `run` are masked, for a moment at most: a process that ends with its
/// run would leave them as they are.
pub async fn run_masked(run: &str) {
    let masked = async {
        while PENDING.lock().contains_key(run) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let _ = tokio::time::timeout(RUN_WAITS, masked).await;
}

/// Masks the output file of a call that never gave its result: dropped before [`Self::done`].
pub(crate) struct MaskUnlessDone {
    left: Option<(CallOutput, OutputMasker)>,
    run: Option<String>,
}

/// How long the result of a call waits at most for its file to be masked; it is done in the background
/// afterwards.
const RESULT_WAITS: Duration = Duration::from_millis(500);

impl MaskUnlessDone {
    pub(crate) fn new(out: &Path, masker: Option<&OutputMasker>) -> Self {
        Self {
            left: CallOutput::of_out(out).zip(masker.cloned()),
            run: crate::jobs::current_job_run(),
        }
    }

    /// The call's result was made of the file: mask it now, on the calling thread.
    pub(crate) fn done(mut self) {
        if let Some((output, by)) = self.left.take() {
            // Its writer has closed it. A process that is being started may hold a copy of the
            // lock for a moment.
            let alone = output.out_alone();
            let deadline = Instant::now() + RESULT_WAITS;
            while let Ok(Masked::Written | Masked::Busy) =
                alone.mask_by(&by.masker, by.reach, deadline)
            {
                if Instant::now() >= deadline {
                    self.left = Some((output, by));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for MaskUnlessDone {
    fn drop(&mut self) {
        if let Some((output, masker)) = self.left.take() {
            output.mask_when_ended(masker, self.run.take());
        }
    }
}

/// The lines of a folder's [`MARKS`]: of each file the last holds.
#[derive(Default)]
struct Marks {
    files: HashMap<String, (Reach, u64)>,
    lines: usize,
}

/// Leave one line for each file `keep` names in the marks of `folder`. A process that dies in it loses
/// marks: the files are read again.
fn rewrite_marks(folder: &Path, keep: impl Fn(&str) -> bool) -> io::Result<()> {
    let path = folder.join(MARKS);
    // Another process adds a line at this moment: a line too many does no harm.
    let Taken::File(mut file, _) = take(&path, Instant::now())? else {
        return Ok(());
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut last = BTreeMap::new();
    for line in text.lines() {
        if let Some(name) = line.splitn(3, ' ').nth(2).filter(|name| keep(name)) {
            last.insert(name, line);
        }
    }
    if last.is_empty() {
        return fs::remove_file(&path);
    }
    let rest: String = last.values().map(|line| format!("{line}\n")).collect();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(rest.as_bytes())
}

impl Marks {
    fn read(folder: &Path) -> Self {
        let text = fs::read_to_string(folder.join(MARKS)).unwrap_or_default();
        let mut marks = HashMap::new();
        let lines = text.lines().count();
        for line in text.lines() {
            let mut words = line.splitn(3, ' ');
            let (Some(reach), Some(length), Some(name)) =
                (words.next(), words.next(), words.next())
            else {
                continue;
            };
            let reach = match reach {
                "s" => Reach::Session,
                "f" => Reach::Forms,
                _ => continue,
            };
            if let Ok(length) = length.parse() {
                marks.insert(name.to_string(), (reach, length));
            }
        }
        Self {
            files: marks,
            lines,
        }
    }

    /// Whether most lines are no longer needed.
    fn repeat(&self) -> bool {
        self.lines > 32 && self.lines > 2 * self.files.len()
    }

    fn has(&self, name: &str, reach: Reach, length: u64) -> bool {
        self.files
            .get(name)
            .is_some_and(|(masked, was)| *masked >= reach && *was == length)
    }
}

struct Part {
    part: usize,
    path: PathBuf,
    file: Held,
    length: u64,
}

/// Bytes `from..to` of the part at index `part`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    part: usize,
    from: u64,
    to: u64,
}

enum Taken {
    File(Held, u64),
    Missing,
    Written,
    Busy,
}

/// How long a masking waits for another one, of this process or of another, to be done with a file.
const OTHER_MASKING: Duration = Duration::from_secs(30);

/// Whether someone writes the file at `path`. One that cannot be looked at counts as written.
pub fn is_written(path: &Path) -> bool {
    let taken = take(path, Instant::now() + OTHER_MASKING);
    !matches!(taken, Ok(Taken::Missing | Taken::File(..)))
}

/// Open `path` so that nobody writes it for as long as it is open, if nobody does now. A file that is
/// being masked is waited for: that masking may know fewer secrets than this one.
/// Not past `deadline`.
fn take(path: &Path, deadline: Instant) -> io::Result<Taken> {
    let mut written = false;
    loop {
        match try_take(path)? {
            Tried::Taken(taken) => return Ok(taken),
            // Looked at twice: another that waits looks as a writer does for a moment.
            Tried::Written if written => return Ok(Taken::Written),
            tried => written = matches!(tried, Tried::Written),
        }
        if Instant::now() >= deadline {
            return Ok(if written { Taken::Written } else { Taken::Busy });
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

enum Tried {
    Taken(Taken),
    Written,
    Masked,
}

fn try_take(path: &Path) -> io::Result<Tried> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Others may read, rename and remove it, not write it: fails while someone has it open for
        // writing. A link is opened itself.
        options.share_mode(0x1 | 0x4).custom_flags(0x0020_0000);
    }
    let file = match options.open(path) {
        Ok(file) => Held(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Tried::Taken(Taken::Missing))
        }
        // ERROR_SHARING_VIOLATION
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(32) => {
            use std::os::windows::fs::OpenOptionsExt;
            // A writer lets others write, a masking does not.
            let beside = options.share_mode(0x1 | 0x2 | 0x4).open(path);
            return Ok(match beside {
                Err(error) if error.raw_os_error() == Some(32) => Tried::Masked,
                _ => Tried::Written,
            });
        }
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a file", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for as long as `file` lives.
        let lock = |how| unsafe { libc::flock(file.as_raw_fd(), how | libc::LOCK_NB) } == 0;
        if !lock(libc::LOCK_EX) {
            let error = io::Error::last_os_error();
            return match error.kind() {
                // A writer's lock is shared, a masking's is not.
                io::ErrorKind::WouldBlock if lock(libc::LOCK_SH) => Ok(Tried::Written),
                io::ErrorKind::WouldBlock => Ok(Tried::Masked),
                _ => Err(error),
            };
        }
    }
    // Its length once it can no longer change.
    let length = file.metadata()?.len();
    Ok(Tried::Taken(Taken::File(file, length)))
}

/// Whether `path` still names `file`, or still nothing.
fn in_place(file: Option<&File>, path: &Path) -> bool {
    let named = fs::symlink_metadata(path);
    let Some(file) = file else {
        return named.is_err();
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((file.metadata(), named), (Ok(held), Ok(named))
            if held.dev() == named.dev() && held.ino() == named.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        named.is_ok()
    }
}

/// A file is the owner's alone from the moment it is made; one of an earlier version is made so.
fn owner_only(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0)
        {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
}

/// At most `max` bytes of the parts' joined text from `at`.
fn read_joined(parts: &mut [Part], at: u64, max: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut begins = 0;
    for part in parts {
        let next = at + bytes.len() as u64;
        let ends = begins + part.length;
        if next >= begins && next < ends && bytes.len() < max {
            part.file.seek(SeekFrom::Start(next - begins))?;
            let room = (ends - next).min((max - bytes.len()) as u64);
            let read = (&mut *part.file).take(room).read_to_end(&mut bytes)?;
            if (read as u64) < room {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        begins = ends;
    }
    Ok(bytes)
}

/// The places that hold a secret. `lost`: the part before whose text some was rotated away, which
/// may have held the beginning of a secret.
fn secrets_in(
    parts: &mut [Part],
    lost: Option<usize>,
    masker: &Redactor,
    window: usize,
    overlap: usize,
) -> io::Result<Vec<Place>> {
    let overlap = overlap.max(masker.longest_secret());
    let window = window.max(overlap * 2);
    let total: u64 = parts.iter().map(|part| part.length).sum();
    let mut found = Vec::new();
    let mut places: Vec<(u64, u64)> = Vec::new();
    // What a later part shows to be a secret may stand in an earlier one: such a text is gone
    // through again.
    for _ in 0..3 {
        places.clear();
        let known = found.len();
        let mut at = 0;
        loop {
            let bytes = read_joined(parts, at, window)?;
            let mut text = String::with_capacity(bytes.len());
            for chunk in bytes.utf8_chunks() {
                text.push_str(chunk.valid());
                text.extend(chunk.invalid().iter().map(|_| '?'));
            }
            let masked = masker.mask_part(&text, &mut found);
            found.truncate(MAX_FOUND);
            let mut from = None;
            let differs = text.bytes().zip(masked.bytes()).map(|(a, b)| a != b);
            for (index, differs) in differs.chain([false]).enumerate() {
                match (differs, from) {
                    (true, None) => from = Some(index),
                    (false, Some(start)) => {
                        places.push((at + start as u64, at + index as u64));
                        from = None;
                    }
                    _ => {}
                }
            }
            if at + bytes.len() as u64 >= total {
                break;
            }
            at += (window - overlap) as u64;
        }
        if at == 0 || found.len() == known {
            break;
        }
    }
    if let Some(lost) = lost {
        let begins = parts[..lost].iter().map(|part| part.length).sum();
        let text = read_joined(parts, begins, masker.longest_secret())?;
        let cut = masker.cut_secret_at_start(&text) as u64;
        if cut > 0 {
            places.push((begins, begins + cut));
        }
    }
    places.sort_unstable();
    let mut split = Vec::new();
    let mut done = 0;
    for (from, to) in places {
        let mut from = from.max(done);
        done = done.max(to);
        let mut begins = 0;
        for (index, part) in parts.iter().enumerate() {
            let ends = begins + part.length;
            if from < to && from < ends {
                let end = to.min(ends);
                split.push(Place {
                    part: index,
                    from: from - begins,
                    to: end - begins,
                });
                from = end;
            }
            begins = ends;
        }
    }
    Ok(split)
}

/// Write `*` over the places, and wait until that is on the disk. No file gets longer.
fn overwrite(parts: &mut [Part], places: &[Place]) -> io::Result<()> {
    const STARS: [u8; 4096] = [b'*'; 4096];
    let mut touched = BTreeSet::new();
    for place in places {
        #[cfg(test)]
        tests::cut_short()?;
        let part = &mut parts[place.part];
        let mut left = place.to.min(part.length).saturating_sub(place.from);
        part.file.seek(SeekFrom::Start(place.from))?;
        while left > 0 {
            let now = left.min(STARS.len() as u64);
            part.file.write_all(&STARS[..now as usize])?;
            left -= now;
        }
        touched.insert(place.part);
    }
    for index in touched {
        parts[index].file.sync_data().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("{}: {error}", parts[index].path.display()),
            )
        })?;
    }
    Ok(())
}

/// What a file's mark is taken for.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Trust {
    /// The file was looked at: it is not read again. For the look at all that was left, which a host takes as it
    /// opens a store: it reads what a dead process left unmarked, not the whole store in every process.
    Marks,
    /// Only a masking of this process with the same secrets counts.
    Process,
}

/// Mask every output file in `folder`, which ish made for a session, that nobody writes.
pub(crate) fn mask_folder(folder: &Path, masker: &Redactor, reach: Reach, trust: Trust) {
    let marks = Marks::read(folder);
    let mut calls = BTreeMap::new();
    for (dir, inside) in [(folder.to_path_buf(), false), (folder.join("jobs"), true)] {
        // A link in place of the folder is not followed.
        if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        owner_only_folder(&dir);
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let call = if name.ends_with(".out") && !inside {
                CallOutput::of_out(&path)
            } else if name.ends_with(".log") {
                CallOutput::of_log(&path)
            } else if let Some(log) = name.strip_suffix(".1").filter(|log| log.ends_with(".log")) {
                CallOutput::of_log(&dir.join(log))
            } else {
                None
            };
            if let Some(call) = call {
                calls.insert(call.name.clone(), call);
            }
        }
    }
    for call in calls.into_values() {
        mask_unwritten(&call, masker, reach, &marks, trust);
    }
}

/// Mask what of a call's files nobody writes: all, or the output file while a job still logs.
fn mask_unwritten(call: &CallOutput, masker: &Redactor, reach: Reach, marks: &Marks, trust: Trust) {
    let deadline = Instant::now() + OTHER_MASKING;
    if let Ok(Masked::Written | Masked::Busy) =
        call.mask_marked(masker, reach, marks, deadline, trust)
    {
        let _ = call
            .out_alone()
            .mask_marked(masker, reach, marks, deadline, trust);
    }
}

fn owner_only_folder(folder: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if fs::symlink_metadata(folder)
            .is_ok_and(|meta| meta.uid() == crate::private::own_uid() && meta.mode() & 0o077 != 0)
        {
            let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// One look at everything that is left: the folders in `base`, this user's output folders;
/// `job_folders`, which hold logs only; each folder in the folders `results`; and the calls with the
/// background logs `logs`.
fn mask_left(
    base: Option<&Path>,
    job_folders: &[PathBuf],
    results: &[PathBuf],
    logs: &[PathBuf],
    masker: &Redactor,
) {
    for entry in base
        .and_then(|base| fs::read_dir(base).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        // The folder of a sandbox without a session is the business of the process that has it.
        let _unused = if name.to_string_lossy().starts_with("session-") {
            None
        } else {
            match crate::output_lock::take_unused(&entry.path()) {
                Some(lock) => lock,
                None => continue,
            }
        };
        mask_folder(&entry.path(), masker, Reach::Forms, Trust::Marks);
    }
    let kept = results.iter().filter_map(|root| fs::read_dir(root).ok());
    let kept = kept.flatten().flatten().map(|entry| entry.path());
    for folder in job_folders.iter().cloned().chain(kept) {
        mask_folder(&folder, masker, Reach::Forms, Trust::Marks);
    }
    for call in logs.iter().filter_map(|log| CallOutput::of_log(log)) {
        let marks = Marks::read(&call.folder);
        mask_unwritten(&call, masker, Reach::Forms, &marks, Trust::Marks);
    }
}

#[derive(Default)]
struct Asked {
    job_folders: BTreeSet<PathBuf>,
    results: BTreeSet<PathBuf>,
    logs: BTreeSet<PathBuf>,
    known: Vec<Redactor>,
}

#[derive(Default)]
struct Waiting {
    running: bool,
    /// Asked for since the running look began.
    asked: Option<Asked>,
}

/// A host opened a session store: mask, on a thread of its own, every output file of this user that
/// no living process writes and that bears no mark of a masking, whichever session it belongs to. `logs` finds the
/// background logs the store knows, wherever they are; `job_folders` hold logs only, and in `results` each
/// session has a folder. `known` has the
/// secrets of the host's agents: nothing else says what a session that is never opened again would hide. Both may
/// take long, or wait for a store that is held up: that holds up the look of no other host. One look runs
/// at a time in a process; hosts that ask meanwhile share the next.
pub fn mask_left_behind(
    job_folders: Vec<PathBuf>,
    results: Vec<PathBuf>,
    logs: impl FnOnce() -> Vec<PathBuf> + Send + 'static,
    known: impl FnOnce() -> Redactor + Send + 'static,
) {
    // (without a thread it is done when a store is next opened)
    let _ = std::thread::Builder::new()
        .name("ish-output-mask".into())
        .spawn(move || {
            look(Asked {
                job_folders: job_folders.into_iter().collect(),
                results: results.into_iter().collect(),
                logs: logs().into_iter().collect(),
                known: vec![known()],
            })
        });
}

/// Look at what `new` asks for, and at what is asked for meanwhile; or leave it to the look that runs.
fn look(new: Asked) {
    static WAITING: parking_lot::Mutex<Waiting> = parking_lot::const_mutex(Waiting {
        running: false,
        asked: None,
    });
    {
        let mut waiting = WAITING.lock();
        let asked = waiting.asked.get_or_insert_with(Default::default);
        asked.job_folders.extend(new.job_folders);
        asked.results.extend(new.results);
        asked.logs.extend(new.logs);
        asked.known.extend(new.known);
        if waiting.running {
            return;
        }
        waiting.running = true;
    }
    loop {
        let Some(asked) = ({
            let mut waiting = WAITING.lock();
            let asked = waiting.asked.take();
            waiting.running = asked.is_some();
            asked
        }) else {
            return;
        };
        let base = crate::os_sandbox::output_base().ok().flatten();
        let folders: Vec<_> = asked.job_folders.into_iter().collect();
        let results: Vec<_> = asked.results.into_iter().collect();
        let logs: Vec<_> = asked.logs.into_iter().collect();
        let masker = Redactor::default();
        for known in &asked.known {
            masker.join(known);
        }
        mask_left(base.as_deref(), &folders, &results, &logs, &masker);
    }
}

#[cfg(test)]
#[path = "output_mask_tests.rs"]
mod tests;

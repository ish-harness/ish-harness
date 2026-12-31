//! The copies of one session: each file's bytes once, named by their SHA-256.

use super::flush;
use super::reasons::Why;
use ish_data_plane::events::RecordReason;
use ish_data_plane::redact::Redactor;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

pub(crate) const HOLDS_SECRET: Why = Why::known(
    RecordReason::Secret,
    "it holds a secret (the value of a known key), which is never copied",
);
/// How much of a file is read at once.
pub(crate) const PIECE: usize = 1024 * 1024;

/// Why nothing is copied while the disk is full or nearly so.
pub(crate) const DISK_FULL: Why =
    Why::known(RecordReason::DiskFull, "the disk is full or nearly full");

/// Why a copy that was made cannot be used.
pub(crate) const NOT_KEPT: Why = Why::known(RecordReason::Cleared, "its copy is no longer kept");

/// What the host is to tell the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub code: NoticeCode,
    pub message: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeCode {
    /// The copies of the session's files take much space.
    CheckpointFilesLarge,
    /// What the session changes is not copied: there is too little space.
    DiskFull,
    /// Not every file was copied before a command: that took too long.
    CheckpointFilesPartial,
    /// The process ended during a restore, and the folder of a file it was replacing is gone.
    RestoreCutShort,
}

/// The bytes free on the volume that holds a folder, `None` when the system does not say.
pub(crate) type FreeSpace = Box<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// The open copies of each session's folder, to be told that the session was removed.
static OPEN: Mutex<Vec<(PathBuf, Weak<RwLock<bool>>)>> = Mutex::new(Vec::new());

/// The session whose copies are in `folder` is removed: no copy is written there any more once
/// this returns, whoever still has it open.
pub(crate) fn close(folder: &Path) {
    let gates: Vec<_> = {
        let mut open = OPEN.lock();
        open.retain(|(_, gate)| gate.strong_count() > 0);
        let of_it = open.iter().filter(|(at, _)| at == folder);
        of_it.filter_map(|(_, gate)| gate.upgrade()).collect()
    };
    for gate in gates {
        // waits for the copy that is being written
        *gate.write() = true;
    }
}

pub(crate) struct Objects {
    folder: PathBuf,
    /// Whether the session was removed; held while a copy is written.
    removed: Arc<RwLock<bool>>,
    used: AtomicU64,
    /// Said once when the copies pass it.
    warn_at: u64,
    /// Nothing is copied while less than this is free.
    keep_free: u64,
    free: Mutex<FreeSpace>,
    masker: Mutex<Option<Redactor>>,
    /// That the disk is full was said in this turn.
    full_said: AtomicBool,
    /// That files are copied later was said in this session.
    slow_said: AtomicBool,
    /// That files are read again before every command was said in this session.
    again_said: AtomicBool,
    stopped_said: AtomicBool,
    notices: Mutex<Vec<Notice>>,
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

impl Objects {
    /// The copies in `folder`, which is made with the first one.
    pub(crate) fn open(folder: PathBuf, warn_at: u64, keep_free: u64) -> Self {
        let mut used = 0;
        for shelf in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            if shelf.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_file(shelf.path());
                continue;
            }
            for entry in std::fs::read_dir(shelf.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                // what a process that ended left half-written
                if entry.file_name().to_string_lossy().ends_with(".part") {
                    let _ = std::fs::remove_file(entry.path());
                } else {
                    used += entry.metadata().map_or(0, |found| found.len());
                }
            }
        }
        let removed = Arc::new(RwLock::new(false));
        {
            let mut open = OPEN.lock();
            open.retain(|(_, gate)| gate.strong_count() > 0);
            open.push((folder.clone(), Arc::downgrade(&removed)));
        }
        Self {
            folder,
            removed,
            used: AtomicU64::new(used),
            warn_at,
            keep_free,
            #[cfg(not(test))]
            free: Mutex::new(Box::new(free_space)),
            // the tests do not depend on the machine's disk
            #[cfg(test)]
            free: Mutex::new(Box::new(|_| Some(u64::MAX))),
            masker: Mutex::new(None),
            full_said: AtomicBool::new(false),
            slow_said: AtomicBool::new(false),
            again_said: AtomicBool::new(false),
            stopped_said: AtomicBool::new(false),
            notices: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    fn add(&self, size: u64) {
        let before = self.used.fetch_add(size, Ordering::Relaxed);
        if before < self.warn_at && before + size >= self.warn_at {
            self.notices.lock().push(Notice {
                code: NoticeCode::CheckpointFilesLarge,
                message: format!(
                    "the copies of files this session changed take more than {} MiB; they are kept until the session is deleted or clear_checkpoint_files removes them",
                    self.warn_at / (1024 * 1024)
                ),
                path: None,
            });
        }
    }

    pub(crate) fn mask_with(&self, masker: Redactor) {
        *self.masker.lock() = Some(masker);
    }

    /// Masks text that is kept or shown. What it finds by its shape does not become a known key.
    pub(crate) fn text_masker(&self) -> Option<Redactor> {
        self.masker.lock().as_ref().map(Redactor::detached)
    }

    /// Why bytes like these are never copied, if so.
    pub(crate) fn refused(&self, bytes: &[u8]) -> Option<Why> {
        let masker = self.masker.lock().clone();
        masker
            .is_some_and(|masker| masker.holds_known(bytes))
            .then_some(HOLDS_SECRET)
    }

    /// Said once: a scan ended its copying early.
    pub(crate) fn slow(&self) {
        if !self.slow_said.swap(true, Ordering::Relaxed) {
            self.notices.lock().push(Notice {
                code: NoticeCode::CheckpointFilesPartial,
                message: "copying the workspace's files before a command takes long: the rest is copied before the next commands; until then, what a command changes in a file not copied yet is listed and cannot be restored".into(),
                path: None,
            });
        }
    }

    /// Said once: a scan was stopped.
    pub(crate) fn stopped(&self) {
        if !self.stopped_said.swap(true, Ordering::Relaxed) {
            self.notices.lock().push(Notice {
                code: NoticeCode::CheckpointFilesPartial,
                message: "listing the workspace was stopped with a cancelled turn: what a command running then changed is not known and cannot be restored".into(),
                path: None,
            });
        }
    }

    /// Said once: the same on a file system that does not tell whether a file changed.
    pub(crate) fn read_again(&self) {
        if !self.again_said.swap(true, Ordering::Relaxed) {
            self.notices.lock().push(Notice {
                code: NoticeCode::CheckpointFilesPartial,
                message: "the file system of the workspace does not tell when a file changed: its files are read again before and after every command, and there is no time for all of them; what a command changes in a file that was not read is listed and cannot be restored".into(),
                path: None,
            });
        }
    }

    /// What became of a file whose restore was cut short is to be said.
    pub(crate) fn cut_short(&self, message: String, path: String) {
        self.notices.lock().push(Notice {
            code: NoticeCode::RestoreCutShort,
            message,
            path: Some(path),
        });
    }

    /// How the free space is asked for.
    #[cfg(test)]
    pub(crate) fn ask_space(&self, free: FreeSpace) {
        *self.free.lock() = free;
    }

    /// A turn starts: that the disk is full may be said again.
    pub(crate) fn turn_starts(&self) {
        self.full_said.store(false, Ordering::Relaxed);
    }

    fn disk_full(&self) -> Why {
        if !self.full_said.swap(true, Ordering::Relaxed) {
            self.notices.lock().push(Notice {
                code: NoticeCode::DiskFull,
                message: format!(
                    "{DISK_FULL}: until there is space, files the session changes are not copied and cannot be restored"
                ),
                path: None,
            });
        }
        DISK_FULL
    }

    /// Whether there is too little space for a copy now.
    pub(crate) fn no_space(&self) -> bool {
        let free = (self.free.lock())(self.there_folder());
        free.is_some_and(|free| free < self.keep_free)
    }

    /// What was not said yet.
    pub(crate) fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.lock())
    }

    /// Where the copy named `hash` is. A name is read from the records, and one that is no hash
    /// is damage of the record.
    fn path(&self, hash: &str) -> Result<PathBuf, Why> {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Why::known(RecordReason::Damaged, "its record is damaged"));
        }
        Ok(self.folder.join(&hash[..2]).join(&hash[2..]))
    }

    /// Keep `bytes` under `hash`. The error says why there is no copy. `flushed`: it is
    /// handed to the drive when this returns, for what is about to be replaced (every copy is checked against
    /// its hash when it is read, so one the system lost is noticed).
    pub(crate) fn put(&self, hash: &str, bytes: &[u8], flushed: bool) -> Result<(), Why> {
        if self.there(hash, bytes.len() as u64, flushed)? {
            return Ok(());
        }
        let mut part = self.part(bytes.len() as u64)?;
        part.write(bytes)?;
        part.place(hash, bytes.len() as u64, flushed)
    }

    /// Whether the copy is there already, and on the disk when `flushed`.
    fn there(&self, hash: &str, size: u64, flushed: bool) -> Result<bool, Why> {
        let path = self.path(hash)?;
        let there = std::fs::metadata(&path).is_ok_and(|found| found.len() == size);
        if !there || !flushed {
            return Ok(there);
        }
        if self.get(hash).is_err() {
            return Ok(false);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| flush::plain(&file, &path))
            .and_then(|()| self.names_flushed(&path))
            .map(|()| true)
            .map_err(|error| unwritten(&error))
    }

    /// Hands the names that lead to the copy at `path` to the drive.
    fn names_flushed(&self, path: &Path) -> std::io::Result<()> {
        flush::plain_folder(path.parent().unwrap_or(&self.folder))?;
        flush::plain_folder(&self.folder)
    }

    /// The folder of the copies, or the one above it that is there.
    fn there_folder(&self) -> &Path {
        let mut above = self.folder.ancestors();
        above.find(|folder| folder.is_dir()).unwrap_or(&self.folder)
    }

    /// Puts all the drive of the copies was handed, the journal beside them included, on the
    /// disk.
    pub(crate) fn full_flush(&self) -> std::io::Result<()> {
        flush::full_folder(self.there_folder())
    }

    /// The device the copies are on, where the system names it.
    pub(crate) fn device(&self) -> Option<u64> {
        #[cfg(test)]
        if super::hooks::STORE_ELSEWHERE.get() {
            return Some(u64::MAX);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let found = std::fs::metadata(self.there_folder()).ok()?;
            Some(found.dev())
        }
        #[cfg(not(unix))]
        None
    }

    /// The start of a copy of `size` bytes, if there is room for it.
    fn part(&self, size: u64) -> Result<Part<'_>, Why> {
        let open = self.removed.read();
        if *open {
            return Err(Why::known(
                RecordReason::Interrupted,
                "the session was removed",
            ));
        }
        // the folder is made with the first copy
        let free = (self.free.lock())(self.there_folder());
        if free.is_some_and(|free| free < self.keep_free.saturating_add(size)) {
            return Err(self.disk_full());
        }
        let make = || {
            // each one by itself: only the last folder of a call is made private
            for folder in [self.folder.parent(), Some(&self.folder)] {
                if let Some(folder) = folder.filter(|folder| !folder.is_dir()) {
                    ish_storage::private_fs::create_private_dir_all(folder)?;
                }
            }
            let path = self
                .folder
                .join(format!("{}.part", uuid::Uuid::new_v4().simple()));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let file = options.open(&path)?;
            Ok(Part {
                objects: self,
                path,
                file: Some(file),
                _open: open,
            })
        };
        make().map_err(|error| self.copy_failed(error))
    }

    fn copy_failed(&self, error: std::io::Error) -> Why {
        match error.kind() {
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => self.disk_full(),
            _ => unwritten(&error),
        }
    }

    /// Takes in the bytes of one file, piece by piece. `size`: how many are expected.
    pub(crate) fn intake(&self, keep: bool, size: u64) -> Intake<'_> {
        let masker = self.masker.lock().clone();
        let overlap = masker
            .as_ref()
            .map_or(0, |masker| masker.longest_known().saturating_sub(1));
        Intake {
            objects: self,
            masker: masker.filter(|_| overlap > 0),
            overlap,
            sum: Sha256::new(),
            length: 0,
            expected: size,
            copy: if keep {
                Copy::Whole(Vec::new())
            } else {
                Copy::None(None)
            },
            tail: Vec::new(),
        }
    }

    /// The bytes named `hash`, checked against it.
    pub(crate) fn get(&self, hash: &str) -> Result<Vec<u8>, Why> {
        let bytes = std::fs::read(self.path(hash)?).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                NOT_KEPT
            } else {
                Why::io(
                    "its copy could not be read",
                    &error,
                    RecordReason::Permission,
                )
            }
        })?;
        if self::hash(&bytes) == hash {
            Ok(bytes)
        } else {
            Err(Why::known(RecordReason::Damaged, "its copy is damaged"))
        }
    }

    pub(crate) fn has(&self, hash: &str) -> Result<bool, Why> {
        Ok(self.path(hash)?.is_file())
    }

    /// Every copy but those named in `kept`, with its size.
    fn others(&self, kept: &HashSet<String>) -> Vec<(PathBuf, u64)> {
        let mut found = Vec::new();
        for shelf in std::fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .flatten()
        {
            let first = shelf.file_name().to_string_lossy().into_owned();
            for entry in std::fs::read_dir(shelf.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                if !kept.contains(&format!("{first}{}", entry.file_name().to_string_lossy())) {
                    let size = entry.metadata().map_or(0, |found| found.len());
                    found.push((entry.path(), size));
                }
            }
        }
        found
    }

    /// Removes every copy but those named in `kept`, as far as it can: the bytes that are free.
    pub(crate) fn remove_but(&self, kept: &HashSet<String>) -> u64 {
        let mut freed = 0;
        for (path, size) in self.others(kept) {
            if std::fs::remove_file(path).is_ok() {
                freed += size;
                self.used
                    .fetch_sub(size.min(self.used()), Ordering::Relaxed);
            }
        }
        freed
    }
}

fn unwritten(error: &std::io::Error) -> Why {
    Why::io(
        "its copy could not be written",
        error,
        RecordReason::Permission,
    )
}

/// A copy that is being written; removed unless it is placed.
struct Part<'a> {
    objects: &'a Objects,
    path: PathBuf,
    file: Option<std::fs::File>,
    /// The session is not removed meanwhile.
    _open: RwLockReadGuard<'a, bool>,
}

impl Part<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), Why> {
        #[cfg(test)]
        if super::hooks::DISK_FULL.get() {
            return Err(self
                .objects
                .copy_failed(std::io::ErrorKind::StorageFull.into()));
        }
        super::hooks::event("write", &self.path);
        match &mut self.file {
            Some(file) => file
                .write_all(bytes)
                .map_err(|error| self.objects.copy_failed(error)),
            None => Ok(()),
        }
    }

    fn place(mut self, hash: &str, size: u64, flushed: bool) -> Result<(), Why> {
        let objects = self.objects;
        let to = objects.path(hash)?;
        let there = std::fs::metadata(&to).map_or(0, |found| found.len());
        let place = |file: Option<std::fs::File>| {
            if let Some(file) = file.filter(|_| flushed) {
                flush::plain(&file, &self.path)?;
            }
            let shelf = to.parent().unwrap_or(&objects.folder);
            if !shelf.is_dir() {
                ish_storage::private_fs::create_private_dir_all(shelf)?;
            }
            #[cfg(test)]
            if super::hooks::COPY_IN_USE.get() {
                std::fs::copy(&self.path, &to)?;
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            std::fs::rename(&self.path, &to)?;
            if flushed {
                objects.names_flushed(&to)?;
            }
            Ok(())
        };
        if let Err(error) = place(self.file.take()) {
            // Windows does not replace a file that is open: a copy of another file with the same
            // bytes, made at the same moment, is as good. It is read to be sure.
            return match objects.there(hash, size, true) {
                Ok(true) => Ok(()),
                _ => Err(objects.copy_failed(error)),
            };
        }
        objects.add(size.saturating_sub(there));
        Ok(())
    }
}

impl Drop for Part<'_> {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

enum Copy<'a> {
    /// None, for the reason given if one was wanted.
    None(Option<Why>),
    /// All of it so far: a small file is written only when no copy is there.
    Whole(Vec<u8>),
    Part(Part<'a>),
}

/// See [`Objects::intake`].
pub(crate) struct Intake<'a> {
    objects: &'a Objects,
    masker: Option<Redactor>,
    overlap: usize,
    sum: Sha256,
    length: u64,
    expected: u64,
    copy: Copy<'a>,
    /// The end of what came before: a key may lie across two pieces.
    tail: Vec<u8>,
}

impl Intake<'_> {
    pub(crate) fn take(&mut self, bytes: &[u8]) {
        self.sum.update(bytes);
        self.length += bytes.len() as u64;
        if let Some(masker) = &self.masker {
            self.tail.extend_from_slice(bytes);
            if masker.holds_known(&self.tail) {
                self.copy = Copy::None(Some(HOLDS_SECRET));
                self.masker = None;
                self.tail = Vec::new();
            } else {
                let old = self.tail.len().saturating_sub(self.overlap);
                self.tail.drain(..old);
            }
        }
        if let Copy::Whole(whole) = &mut self.copy {
            if whole.len() + bytes.len() <= PIECE {
                whole.extend_from_slice(bytes);
                return;
            }
            let whole = std::mem::take(whole);
            self.copy = match self.objects.part(self.expected) {
                Ok(part) => Copy::Part(part),
                Err(why) => Copy::None(Some(why)),
            };
            self.write(&whole);
        }
        self.write(bytes);
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Copy::Part(part) = &mut self.copy {
            if let Err(why) = part.write(bytes) {
                self.copy = Copy::None(Some(why));
            }
        }
    }

    /// The name of the bytes, how many they are, and why there is no copy of them.
    pub(crate) fn end(self, flushed: bool) -> (String, u64, Option<Why>) {
        let name = hex(&self.sum.finalize());
        let kept = match self.copy {
            Copy::None(why) => why.map_or(Ok(()), Err),
            Copy::Whole(bytes) => self.objects.put(&name, &bytes, flushed),
            Copy::Part(part) => match self.objects.there(&name, self.length, flushed) {
                Ok(true) => Ok(()),
                Ok(false) => part.place(&name, self.length, flushed),
                Err(why) => Err(why),
            },
        };
        (name, self.length, kept.err())
    }
}

pub(super) fn free_space(folder: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
        let mut found = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: a NUL-terminated path and room for the answer, both outliving the call.
        if unsafe { libc::statvfs(path.as_ptr(), found.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: zeroed is a valid value, and the call filled it.
        let found = unsafe { found.assume_init() };
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        Some((found.f_bavail as u64).saturating_mul(found.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                folder: *const u16,
                available: *mut u64,
                total: *mut u64,
                free: *mut u64,
            ) -> i32;
        }
        let path: Vec<u16> = folder.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut available = 0;
        // SAFETY: a NUL-terminated path and room for one answer; the others may be null.
        let done = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (done != 0).then_some(available)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = folder;
        None
    }
}

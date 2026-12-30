//! What ish remembers on this machine about the containers it made: which installation made them, which process uses
//! one now, and when it was last used. A container is only ever removed on the word of these records and its label.

use crate::output_lock::FolderLock;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Present in a record once its container was made.
const MADE: &str = "made";
/// Its time of change is the container's last use; it holds the idle limit in seconds.
const USED: &str = "used";
/// The start of the name of a file that lists the containers of one session.
const SESSION: &str = "session-";
/// In a record: the empty folders of this machine that its container has mounted read-only and ish made.
const FOLDERS: &str = "folders";
/// The empty folders ish made so that a container could have them read-only, for all records.
const MADE_FOLDERS: &str = "made-folders";
/// Held while folders are made or removed: two processes never settle them at once.
const FOLDERS_LOCK: &str = "folders.lock";
/// A record whose container is gone is forgotten after this long.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The records of one ish installation: a folder with one folder for each container.
#[derive(Clone, Debug)]
pub(super) struct Records {
    root: PathBuf,
}

/// Marks a record as in use by this process until it is dropped.
#[derive(Debug)]
pub(super) struct Held {
    folder: PathBuf,
    _lock: FolderLock,
}

/// A container no process uses.
pub(super) struct Left {
    pub(super) removable: bool,
    _taken: Option<crate::private::Held>,
}

/// Where ish keeps what outlives a process, sessions too.
pub(super) fn data_dir() -> Option<PathBuf> {
    if let Some(folder) = std::env::var_os("ISH_CONFIG_DIR").filter(|folder| !folder.is_empty()) {
        return Some(folder.into());
    }
    let data = ish_data_plane::paths::user_data_dir(&|name| std::env::var_os(name));
    // Without a home folder there is no place that is the user's.
    if !data.is_absolute() {
        return None;
    }
    Some(data.join("ish"))
}

impl Records {
    /// The records of this user: beside ish's sessions.
    pub(super) fn of_user() -> Result<Records, String> {
        let data = data_dir().ok_or("no home folder to keep the records of containers in")?;
        Ok(Records::at(data.join("sandboxes")))
    }

    pub(super) fn at(root: PathBuf) -> Records {
        Records { root }
    }

    /// The name of this installation, which its containers carry as their label.
    pub(super) fn installation(&self) -> Result<String, String> {
        let fail = |e: std::io::Error| {
            format!(
                "could not keep the records of containers in '{}': {e}",
                self.root.display()
            )
        };
        crate::private::create_dir_all(&self.root).map_err(fail)?;
        let path = self.root.join("installation");
        let read = || {
            std::fs::read_to_string(&path)
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        };
        if let Some(known) = read() {
            return Ok(known);
        }
        let made = uuid::Uuid::new_v4().simple().to_string();
        // Written beside and linked into place, so two processes that start at once agree on one name.
        let beside = self.root.join(format!("installation-{made}"));
        crate::private::write(&beside, made.as_bytes()).map_err(fail)?;
        let linked = std::fs::hard_link(&beside, &path);
        let named = match (linked, read()) {
            (_, Some(known)) => Ok(known),
            // No links on this file system, or a damaged file: this name replaces it.
            (_, None) => ish_data_plane::paths::replace_file(&beside, &path)
                .map(|()| made.clone())
                .map_err(fail),
        };
        let _ = std::fs::remove_file(&beside);
        named
    }

    fn folder(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// Marks container `name` as used by this process.
    pub(super) fn hold(&self, name: &str) -> Result<Held, String> {
        let folder = self.folder(name);
        let mut tries = 0;
        let held = loop {
            let held =
                crate::private::create_dir_all(&folder).and_then(|()| FolderLock::hold(&folder));
            // Another process looks right now whether it is left behind.
            if held.is_ok() || tries == 20 {
                break held;
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(10));
        };
        held.map(|lock| Held {
            folder: folder.clone(),
            _lock: lock,
        })
        .map_err(|e| {
            format!(
                "could not keep the record of a container in '{}': {e}",
                folder.display()
            )
        })
    }

    /// Whether `name` is left from a process that is gone and may be removed: at once, or for a session's once its
    /// idle limit passed since its last use. `None` while a process uses it. Nobody can start using it before the
    /// answer is dropped.
    pub(super) fn left_behind(&self, name: &str, session: bool, now: SystemTime) -> Option<Left> {
        let folder = self.folder(name);
        // A program that this process starts at this moment has the lock too until it runs.
        let taken = (0..10).find_map(|attempt| {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(10));
            }
            crate::output_lock::unheld(&folder)
        })?;
        Some(Left {
            removable: !session || self.unused_too_long(name, now),
            _taken: taken,
        })
    }

    fn unused_too_long(&self, name: &str, now: SystemTime) -> bool {
        let folder = self.folder(name);
        let used = folder.join(USED);
        let idle: u64 = match std::fs::read_to_string(&used).map(|text| text.trim().parse()) {
            Ok(Ok(seconds)) => seconds,
            // No record of a container this installation made: nobody can find it again.
            _ => return true,
        };
        if idle == 0 {
            return false;
        }
        let since = std::fs::metadata(&used)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .unwrap_or_default();
        since >= Duration::from_secs(idle)
    }

    /// Whether the record says that the container `name` was made.
    pub(super) fn has_made(&self, name: &str) -> bool {
        self.folder(name).join(MADE).exists()
    }

    /// The names of the containers the session `key` stands for was given.
    pub(super) fn names_of(&self, key: &str) -> Vec<String> {
        let known = std::fs::read_to_string(self.root.join(format!("{SESSION}{key}")));
        let known = known.unwrap_or_default();
        known.lines().map(str::to_string).collect()
    }

    pub(super) fn set_names(&self, key: &str, names: &[String]) {
        let path = self.root.join(format!("{SESSION}{key}"));
        let _ = if names.is_empty() {
            std::fs::remove_file(&path)
        } else {
            crate::private::write(&path, names.join("\n").as_bytes())
        };
    }

    /// Makes the folders of `wanted` that are not there, with `make`, and notes that the container `name` has
    /// those of `mounted` ish made, now or for an earlier container: they are removed with the last one.
    pub(super) fn keep_folders(
        &self,
        name: &str,
        wanted: &[PathBuf],
        mounted: impl FnOnce() -> Vec<PathBuf>,
    ) -> std::io::Result<()> {
        let _lock = self.lock_folders()?;
        let mut made = self.list(&self.root.join(MADE_FOLDERS));
        for folder in wanted {
            match std::fs::create_dir(folder) {
                Ok(()) if !made.contains(folder) => made.push(folder.clone()),
                Ok(()) => {}
                // There by now, or a folder nothing can be made in: what is not there is not mounted, and said.
                Err(_) => {}
            }
        }
        let mut held = mounted();
        held.retain(|folder| made.contains(folder));
        self.set_list(&self.folder(name).join(FOLDERS), &held)?;
        self.set_list(&self.root.join(MADE_FOLDERS), &made)
    }

    /// The container `name` is gone: of the folders ish made for it, those no other record names and that are still
    /// empty are removed.
    pub(super) fn give_back(&self, name: &str) {
        let Ok(_lock) = self.lock_folders() else {
            return;
        };
        let own = self.folder(name).join(FOLDERS);
        let held = self.list(&own);
        let _ = std::fs::remove_file(&own);
        if held.is_empty() {
            return;
        }
        let others: Vec<PathBuf> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|record| self.list(&record.path().join(FOLDERS)))
            .collect();
        let mut made = self.list(&self.root.join(MADE_FOLDERS));
        for folder in held.iter().filter(|folder| !others.contains(folder)) {
            // Only an empty folder goes; one that has something in it is the user's now.
            let _ = std::fs::remove_dir(folder);
            made.retain(|known| known != folder);
        }
        let _ = self.set_list(&self.root.join(MADE_FOLDERS), &made);
    }

    fn lock_folders(&self) -> std::io::Result<std::fs::File> {
        crate::private::create_dir_all(&self.root)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join(FOLDERS_LOCK))?;
        file.lock()?;
        Ok(file)
    }

    /// The paths a list file holds, one a line (a path that holds a line break is never listed).
    fn list(&self, file: &Path) -> Vec<PathBuf> {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        text.lines().map(PathBuf::from).collect()
    }

    fn set_list(&self, file: &Path, paths: &[PathBuf]) -> std::io::Result<()> {
        if paths.is_empty() {
            let _ = std::fs::remove_file(file);
            return Ok(());
        }
        let lines = paths.iter().filter_map(|path| path.to_str());
        let lines: Vec<&str> = lines.filter(|line| !line.contains('\n')).collect();
        crate::private::write(file, lines.join("\n").as_bytes())
    }

    /// Forgets the container `name` for good.
    pub(super) fn forget(&self, name: &str) {
        self.give_back(name);
        remove(&self.folder(name));
    }

    /// Forgets the records nobody uses whose last use is long ago.
    pub(super) fn sweep(&self, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let folder = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let of_session = entry.file_name().to_string_lossy().starts_with(SESSION);
                let changed = entry.metadata().and_then(|meta| meta.modified());
                let since = changed.ok().and_then(|at| now.duration_since(at).ok());
                if of_session && since.is_some_and(|since| since >= FORGOTTEN_AFTER) {
                    let _ = std::fs::remove_file(&folder);
                }
                continue;
            }
            let old = [USED, MADE, ""]
                .iter()
                .find_map(|name| std::fs::metadata(folder.join(name)).ok()?.modified().ok())
                .and_then(|at| now.duration_since(at).ok())
                .is_some_and(|since| since >= FORGOTTEN_AFTER);
            if old && crate::output_lock::unheld(&folder).is_some() {
                self.give_back(&entry.file_name().to_string_lossy());
                remove(&folder);
            }
        }
    }
}

/// Removes a record: the files ish puts there and then the folder, nothing else.
fn remove(folder: &Path) {
    for name in [MADE, USED, FOLDERS, crate::output_lock::LOCK_FILE] {
        let _ = std::fs::remove_file(folder.join(name));
    }
    let _ = std::fs::remove_dir(folder);
}

impl Held {
    /// Whether the record says its container was made.
    pub(super) fn made(&self) -> bool {
        self.folder.join(MADE).exists()
    }

    pub(super) fn set_made(&self, made: bool) {
        let path = self.folder.join(MADE);
        let _ = if made {
            crate::private::write(&path, b"")
        } else {
            std::fs::remove_file(&path)
        };
    }

    /// Notes a use now, with the idle limit that holds.
    pub(super) fn used(&self, idle: Duration) {
        let seconds = idle.as_secs_f64().ceil() as u64;
        let _ = crate::private::write(&self.folder.join(USED), seconds.to_string().as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installation_keeps_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::at(dir.path().join("sandboxes"));
        let name = records.installation().unwrap();
        assert_eq!(name.len(), 32);
        assert_eq!(records.installation().unwrap(), name);
        assert_eq!(std::fs::read_dir(&records.root).unwrap().count(), 1);
    }

    #[test]
    fn a_container_in_use_is_never_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::at(dir.path().to_path_buf());
        let held = records.hold("ish-a").unwrap();
        held.used(Duration::from_secs(60));
        let later = SystemTime::now() + Duration::from_secs(3600);
        assert!(records.left_behind("ish-a", true, later).is_none());
        assert!(records.left_behind("ish-a", false, later).is_none());
        drop(held);
        assert!(
            records
                .left_behind("ish-a", false, SystemTime::now())
                .unwrap()
                .removable
        );
    }

    #[test]
    fn a_sessions_container_waits_for_its_idle_limit() {
        let dir = tempfile::tempdir().unwrap();
        let records = Records::at(dir.path().to_path_buf());
        records.hold("ish-s").unwrap().used(Duration::from_secs(60));
        let now = SystemTime::now();
        assert!(!records.left_behind("ish-s", true, now).unwrap().removable);
        let later = now + Duration::from_secs(120);
        assert!(records.left_behind("ish-s", true, later).unwrap().removable);
        records.hold("ish-s").unwrap().used(Duration::ZERO);
        assert!(!records.left_behind("ish-s", true, later).unwrap().removable);
        records.sweep(now + FORGOTTEN_AFTER * 2);
        assert!(!records.folder("ish-s").exists());
    }
}

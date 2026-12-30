//! The output folders of a session's copy.
//!
//! The history of a copied session names files of its source: outputs of commands, MCP results and
//! the logs of background jobs. The copy gets folders of its own with those files, so that it can
//! still read them when the source is deleted.
//!
//! - Only what the copied texts name goes along: a file of a turn the copy does not have is named by
//!   nothing it has. A log goes with the file kept when it was rotated and with its positions.
//! - A file is a hard link where the system can make one, else a copy. The bytes of a link are
//!   shared: masking a file ([`crate::output_mask`]) masks it for both. The log of a job that still
//!   runs grows in both; once it is rotated the copy keeps the older part.
//! - The marks of masked files and the positions of rotated logs are copied, never linked: each
//!   folder changes its own. Lock files and the notes of a masking under way stay behind; a note
//!   that a dead process left is worked off first.
//! - The log of a job may lie outside the session's folder, in one that all sessions share. The copy
//!   has it in its own folder.
//! - Links in the folders are not followed and not taken along.
//!
//! A folder that a caller chose for the outputs is not a session's: both go on using it.
//!
//! **A crash half-way.** Before the first file, a new folder gets a note, [`NOTE`], with the copy's
//! id and the store its row will be in, locked for as long as the copying lives. When the row is
//! stored the note goes. A note that nobody holds was left by a dead process:
//! [`sweep_unfinished`] removes the folder, or the note alone when the row is there after all.

use crate::mcp::model_output::session_output_id;
use crate::os_sandbox::{
    ensure_user_temp_root, output_base, real_folder, session_folder_name, user_temp_dir,
};
use crate::output_mask::{mask_folder, CallOutput, Reach, Trust, MARKS};
use crate::session_outputs::plain;
use ish_data_plane::redact::Redactor;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The file that says a folder is a copy's that may not be stored yet.
const NOTE: &str = ".ish-fork";

type Link = Box<dyn Fn(&Path, &Path) -> io::Result<()>>;

/// The folders of the copy of a session. What was made of them is removed again when this is
/// dropped before [`Self::keep`].
pub struct ForkedOutputs {
    /// The first is that of the command outputs, which also takes the logs.
    folders: Vec<Folder>,
    logs: Vec<Log>,
    /// What the notes say.
    note: Vec<u8>,
    link: Link,
    /// What the files are masked with that nobody writes.
    masker: Redactor,
}

struct Folder {
    source: PathBuf,
    target: PathBuf,
    /// The source's folder name and the copy's.
    from: String,
    to: String,
    /// The name of the folder both are in, where the names alone could be something else.
    within: Option<String>,
    /// The locked note, once the folder is made.
    held: Option<File>,
    /// The files brought so far, by their names in it, with what each source was then.
    taken: BTreeMap<String, Stamp>,
}

/// The log of an ended job that lies outside the session's folders.
struct Log {
    source: PathBuf,
    /// Its name in the copy's folder.
    name: String,
    /// Both paths as text.
    from: String,
    to: String,
}

/// The files of a session's folders that texts name, with what follows each name there.
#[derive(Debug, Clone, Default)]
pub struct Named(BTreeSet<(usize, String)>);

impl Named {
    fn has(&self, folder: usize, name: &str) -> bool {
        self.0
            .range((folder, name.to_string())..)
            .take_while(|(at, text)| *at == folder && text.starts_with(name))
            .any(|(_, text)| !text[name.len()..].starts_with(in_name))
    }
}

fn in_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '%' | '~')
}

fn separates(c: char) -> bool {
    matches!(c, '/' | '\\')
}

impl Folder {
    /// Where `text` names this folder as a whole part of a path.
    fn places(&self, text: &str) -> Vec<usize> {
        let whole = |at: &usize| {
            let (before, after) = (&text[..*at], &text[*at + self.from.len()..]);
            let parent = before.trim_end_matches(separates);
            parent.len() < before.len()
                && !after.starts_with(in_name)
                && self.within.as_ref().is_none_or(|within| {
                    parent
                        .strip_suffix(within.as_str())
                        .is_some_and(|rest| rest.ends_with(separates))
                })
        };
        let found = text.match_indices(&self.from).map(|(at, _)| at);
        found.filter(whole).collect()
    }

    /// Make the folder, with its note before anything else is in it.
    fn make(&mut self, note: &[u8]) -> io::Result<()> {
        if self.held.is_some() {
            return Ok(());
        }
        ensure_user_temp_root(&self.target)?;
        if let Some(root) = self.target.parent() {
            crate::private::create_dir_all(root)?;
        }
        if fs::symlink_metadata(&self.target).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        crate::private::create_dir_all(&self.target)?;
        let made: io::Result<File> = (|| {
            let mut held = crate::private::create_file(&self.target.join(NOTE))?;
            // waits only for a sweep that looks at the note, which says nothing yet
            held.lock()?;
            held.write_all(note)?;
            held.sync_all()?;
            Ok(held)
        })();
        match made {
            Ok(held) => {
                self.held = Some(held);
                Ok(())
            }
            Err(error) => {
                remove_noted(&self.target);
                Err(error)
            }
        }
    }

    fn remove(&mut self) {
        // closed first: Windows does not remove a folder with an open file
        if self.held.take().is_some() {
            remove_noted(&self.target);
        }
        self.taken.clear();
    }
}

impl ForkedOutputs {
    /// Folders for session `new_id`, a copy of session `id` that will be stored in the file `store`, whose
    /// `kept` are the folders with those of the command outputs and of the MCP results; without them, in
    /// the temporary folder. Nothing is made yet.
    pub fn of_session(
        id: &str,
        new_id: &str,
        store: Option<&Path>,
        kept: [Option<&Path>; 2],
    ) -> io::Result<Self> {
        let link = Box::new(|from: &Path, to: &Path| fs::hard_link(from, to));
        // refused when it is not this user's
        let base = output_base()?.unwrap_or_else(|| user_temp_dir("tool-output"));
        Self::in_base(&base, kept, id, new_id, store, link)
    }

    fn in_base(
        base: &Path,
        kept: [Option<&Path>; 2],
        id: &str,
        new_id: &str,
        store: Option<&Path>,
        link: Link,
    ) -> io::Result<Self> {
        let named = |from: &str, to: &str| (session_folder_name(from), session_folder_name(to));
        let [commands, results] = kept.map(|root| {
            // another id has them in the temporary folder
            let root = root.filter(|_| plain(id) && plain(new_id))?;
            Some((root, (id.to_string(), new_id.to_string())))
        });
        let mcp = named(&session_output_id(id), &session_output_id(new_id));
        let mut folders = Vec::new();
        for (root, (from, to)) in [
            commands.unwrap_or((base, named(id, new_id))),
            results.unwrap_or((base, mcp)),
        ] {
            let (source, target) = (root.join(&from), root.join(&to));
            real_folder(&source)?;
            if fs::symlink_metadata(&target).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is there already", target.display()),
                ));
            }
            // A bare session id can stand in a path of anything: only what is in this very folder
            // counts.
            let within = (from == id).then(|| root.file_name()).flatten();
            folders.push(Folder {
                source,
                target,
                from,
                to,
                within: within.map(|name| name.to_string_lossy().into_owned()),
                held: None,
                taken: BTreeMap::new(),
            });
        }
        Ok(Self {
            folders,
            logs: Vec::new(),
            note: note_of(new_id, store)?,
            link,
            masker: Redactor::default(),
        })
    }

    /// The files of the copy hide what `masker` knows, also when no session is ever opened with them.
    pub fn hiding(mut self, masker: Redactor) -> Self {
        self.masker = masker;
        self
    }

    /// Take the log of an ended job along; its path in the copy.
    pub fn take_log(&mut self, log: &str) -> String {
        if let Some(known) = self.logs.iter().find(|known| known.from == log) {
            return known.to.clone();
        }
        let source = PathBuf::from(log);
        let inside = |folder: &Folder| source.starts_with(&folder.source);
        let file = source.file_name().map(|name| name.to_string_lossy());
        let Some(file) = file.filter(|_| !self.folders.iter().any(inside)) else {
            return self.rename(log);
        };
        let mut name = format!("jobs/{file}");
        // a name of the session's own folder, or of a log from yet another one
        let mut others = 0;
        while self.folders[0].source.join(&name).exists() || self.has_log(&name) {
            others += 1;
            name = format!("jobs/{others}-{file}");
        }
        let to = under(&self.folders[0].target, &name);
        let to = to.to_string_lossy().into_owned();
        self.logs.push(Log {
            source,
            name,
            from: log.to_string(),
            to: to.clone(),
        });
        to
    }

    fn has_log(&self, name: &str) -> bool {
        self.logs.iter().any(|log| log.name == name)
    }

    /// Whether no file was brought.
    pub fn is_empty(&self) -> bool {
        self.folders.iter().all(|folder| folder.held.is_none())
    }

    /// Note which files `text`, plain or JSON, names.
    pub fn look(&self, text: &str, named: &mut Named) {
        let ends = |c: char| c.is_whitespace() || c.is_control() || "\"'`<>|*?".contains(c);
        for (index, folder) in self.folders.iter().enumerate() {
            for at in folder.places(text) {
                let rest = &text[at + folder.from.len()..];
                let rest = rest.split(ends).next().unwrap_or("");
                let parts: Vec<_> = rest.split(separates).filter(|p| !p.is_empty()).collect();
                if !parts.is_empty() {
                    named.0.insert((index, parts.join("/")));
                }
            }
        }
    }

    /// `text`, plain or JSON, with the copy's path for every path of the source's files.
    pub fn rename(&self, text: &str) -> String {
        let mut text = text.to_string();
        for log in &self.logs {
            let quoted = |path: &str| {
                let json = serde_json::to_string(path).unwrap_or_default();
                json.trim_matches('"').to_string()
            };
            text = replace_whole(&text, &log.from, &log.to);
            let (from, to) = (quoted(&log.from), quoted(&log.to));
            if from != log.from {
                text = replace_whole(&text, &from, &to);
            }
        }
        for folder in &self.folders {
            let mut renamed = String::with_capacity(text.len());
            let mut done = 0;
            for at in folder.places(&text) {
                renamed.push_str(&text[done..at]);
                renamed.push_str(&folder.to);
                done = at + folder.from.len();
            }
            renamed.push_str(&text[done..]);
            text = renamed;
        }
        text
    }

    /// Bring the files that are `named` and the logs, and nothing else. Called again, it changes only
    /// what is different since: a file that is new, was rotated or, when it is a copy, was written.
    pub fn take(&mut self, named: &Named) -> io::Result<()> {
        for index in 0..self.folders.len() {
            let mut files: Vec<(PathBuf, String)> = Vec::new();
            let mut marks = BTreeMap::new();
            let source = &self.folders[index].source;
            if real_folder(source)?.is_some() {
                list(source, "", &mut files)?;
                files.retain(|(_, name)| {
                    let log = [".log.1", ".log.pos"].iter().any(|end| {
                        let call = name.strip_suffix(end);
                        call.is_some_and(|call| named.has(index, &format!("{call}.log")))
                    });
                    log || named.has(index, name)
                });
                if !files.is_empty() {
                    finish_masking(source, &self.masker);
                }
                // Before the files: what a mark says is masked was masked when its file is linked.
                marks = marks_in(source);
            }
            for log in self.logs.iter().filter(|_| index == 0) {
                self.bring_log(log, &mut files, &mut marks);
            }
            let wanted: BTreeSet<_> = files.iter().map(|(_, name)| name.clone()).collect();
            let folder = &mut self.folders[index];
            for name in folder.taken.keys().filter(|name| !wanted.contains(*name)) {
                gone(fs::remove_file(under(&folder.target, name)))?;
            }
            folder.taken.retain(|name, _| wanted.contains(name));
            if files.is_empty() {
                folder.remove();
                continue;
            }
            folder.make(&self.note)?;
            let mut lines = String::new();
            for (source, name) in files {
                let target = under(&folder.target, &name);
                if let Some(parent) = target.parent() {
                    crate::private::create_dir_all(parent)?;
                }
                // Looked at before it is brought: a change meanwhile is seen the next time.
                let Some(now) = Stamp::of(&source)? else {
                    continue;
                };
                let before = folder.taken.get(&name);
                if before.is_some_and(|before| before.is(&now) || is_link(&source, &target)) {
                    continue;
                }
                folder.taken.insert(name.clone(), now);
                if bring(&source, &target, &self.link)? {
                    if let Some((reach, length)) = marks.get(&name) {
                        lines.push_str(&format!("{reach} {length} {name}\n"));
                    }
                }
            }
            if !lines.is_empty() {
                crate::private::append_file(&folder.target.join(MARKS))?
                    .write_all(lines.as_bytes())?;
            }
        }
        Ok(())
    }

    /// The files of `log` with their names in the copy, and their marks.
    fn bring_log(
        &self,
        log: &Log,
        files: &mut Vec<(PathBuf, String)>,
        marks: &mut BTreeMap<String, (String, String)>,
    ) {
        // only this call: the folder is not the session's
        if let Some(call) = CallOutput::of_log(&log.source).filter(|call| call.note().exists()) {
            let _ = call.mask(&self.masker, Reach::Forms);
        }
        let parent = log.source.parent().unwrap_or(Path::new(""));
        let (folder, prefix) = match parent.parent() {
            Some(folder) if parent.file_name() == Some(OsStr::new("jobs")) => (folder, "jobs/"),
            _ => (parent, ""),
        };
        let known = marks_in(folder);
        let file = log.source.file_name().unwrap_or_default().to_string_lossy();
        for end in ["", ".1", ".pos"] {
            let mut source = log.source.clone().into_os_string();
            source.push(end);
            let source = PathBuf::from(source);
            // a link is not followed
            if !fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let name = format!("{}{end}", log.name);
            if let Some(mark) = known.get(&format!("{prefix}{file}{end}")) {
                marks.insert(name.clone(), mark.clone());
            }
            files.push((source, name));
        }
    }

    /// Hide in the files brought what the copy's masker knows. The marks that came along may be of
    /// one that knew less, so this is done before the copy is stored: a process that dies then leaves
    /// no copy that trusts them.
    pub fn hide(&self) {
        for folder in self.folders.iter().filter(|folder| folder.held.is_some()) {
            mask_folder(&folder.target, &self.masker, Reach::Forms, Trust::Process);
        }
    }

    /// The copy is stored: its folders stay.
    pub fn keep(mut self) {
        // A copy of a file that is still written has no writer of its own.
        self.hide();
        for folder in &mut self.folders {
            if let Some(held) = folder.held.take() {
                let _ = fs::remove_file(folder.target.join(NOTE));
                drop(held);
            }
        }
    }
}

impl Drop for ForkedOutputs {
    fn drop(&mut self) {
        self.folders.iter_mut().for_each(Folder::remove);
    }
}

/// The note of the copy `id` in the store file `store`: the id, then the file. A store in memory ends
/// with its process, and so do the copies made in it: its notes name a store that no other can be.
/// What such a process leaves behind when it is killed stays in the temporary folder, as all outputs
/// of its sessions do.
fn note_of(id: &str, store: Option<&Path>) -> io::Result<Vec<u8>> {
    let store = match store {
        Some(store) => ish_data_plane::paths::canonicalize(store)?.into_os_string(),
        None => format!("memory:{}", uuid::Uuid::new_v4()).into(),
    };
    Ok([id.as_bytes(), b"\n", store.as_encoded_bytes()].concat())
}

/// The file `store` was opened: remove the folders of copies that a dead process did not store in it.
/// `stored` says whether the store has a session, or `None` when that cannot be told. Folders of
/// other stores, and those whose copying still runs, are left alone.
pub fn sweep_unfinished(store: &Path, kept: &[PathBuf], stored: impl Fn(&str) -> Option<bool>) {
    let base = output_base().ok().flatten();
    let kept = kept.iter().map(PathBuf::as_path);
    let roots: Vec<_> = base.as_deref().into_iter().chain(kept).collect();
    sweep_in(&roots, store, stored);
}

fn sweep_in(roots: &[&Path], store: &Path, stored: impl Fn(&str) -> Option<bool>) {
    let Ok(store) = ish_data_plane::paths::canonicalize(store) else {
        return;
    };
    for entry in roots
        .iter()
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .flatten()
    {
        // The entry's own type: a link to a folder is not a folder here.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let note = entry.path().join(NOTE);
        let Ok(mut held) = no_follow(OpenOptions::new().read(true).write(true)).open(&note) else {
            continue;
        };
        if held.try_lock().is_err() {
            continue;
        }
        let mut text = Vec::new();
        if held.read_to_end(&mut text).is_err() {
            continue;
        }
        let Some(end) = text.iter().position(|byte| *byte == b'\n') else {
            continue;
        };
        let Some(id) = std::str::from_utf8(&text[..end]).ok() else {
            continue;
        };
        if text[end + 1..] != *store.as_os_str().as_encoded_bytes() {
            continue;
        }
        // asked under the lock: whoever held it has stored the copy by now, or never will
        match stored(id) {
            Some(true) => {
                let _ = fs::remove_file(&note);
            }
            Some(false) => {
                drop(held);
                remove_noted(&entry.path());
            }
            None => {}
        }
    }
}

/// Remove `folder`, its note last: a removal that is cut short is finished by the next sweep. It is moved
/// aside first and emptied again when something is made in it all the same ([`crate::output_gone`]): a
/// masking that looks at the folder meanwhile writes its marks there.
fn remove_noted(folder: &Path) {
    let _ = crate::output_gone::remove_by(folder, remove_note_last);
}

fn remove_note_last(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)?.flatten() {
        if entry.file_name() == NOTE {
            continue;
        }
        gone(match entry.file_type() {
            Ok(kind) if kind.is_dir() => fs::remove_dir_all(entry.path()),
            _ => fs::remove_file(entry.path()).or_else(|_| fs::remove_dir(entry.path())),
        })?;
    }
    fs::remove_dir_all(folder)
}

fn gone(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// `name`, with `/` between folders, in `folder`.
fn under(folder: &Path, name: &str) -> PathBuf {
    name.split('/')
        .fold(folder.to_path_buf(), |path, part| path.join(part))
}

/// `text` with `to` for the path `from` where no longer name begins with it.
fn replace_whole(text: &str, from: &str, to: &str) -> String {
    let mut renamed = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let after = &rest[at + from.len()..];
        renamed.push_str(&rest[..at]);
        renamed.push_str(if after.starts_with(in_name) { from } else { to });
        rest = after;
    }
    renamed.push_str(rest);
    renamed
}

/// Half a masked secret is not found again once its note is gone with the source: do now what a
/// dead process left to do.
fn finish_masking(folder: &Path, masker: &Redactor) {
    let noted = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".mask"));
    if noted {
        mask_folder(folder, masker, Reach::Forms, Trust::Process);
    }
}

/// The marks in `folder`: a file's name → with what and at which length it was masked last.
fn marks_in(folder: &Path) -> BTreeMap<String, (String, String)> {
    let mut text = String::new();
    if let Ok(mut marks) = open(&folder.join(MARKS)) {
        let _ = marks.read_to_string(&mut text);
    }
    let line = |line: &str| {
        let mut words = line.splitn(3, ' ').map(str::to_string);
        let (reach, length) = (words.next()?, words.next()?);
        Some((words.next()?, (reach, length)))
    };
    text.lines().filter_map(line).collect()
}

/// The files in the real folder `folder` and in the real folders in it, by their names there, but for
/// what ish keeps for itself: locks, notes, marks.
fn list(folder: &Path, prefix: &str, files: &mut Vec<(PathBuf, String)>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let name = format!("{prefix}{name}");
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => list(&entry.path(), &format!("{name}/"), files)?,
            Ok(kind) if kind.is_file() => files.push((entry.path(), name)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Which file is at a path, and as of when.
#[derive(Debug, PartialEq)]
struct Stamp {
    /// Its device and number: a log rotated into another's place may have the other's length and times.
    /// `None`: the system does not tell.
    file: Option<(u64, u64)>,
    length: u64,
    modified: Option<std::time::SystemTime>,
}

impl Stamp {
    /// `None`: there is no file.
    fn of(path: &Path) -> io::Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        Ok(Some(Self {
            #[cfg(unix)]
            file: {
                use std::os::unix::fs::MetadataExt;
                Some((meta.dev(), meta.ino()))
            },
            #[cfg(windows)]
            file: file_id(path),
            #[cfg(not(any(unix, windows)))]
            file: None,
            length: meta.len(),
            modified: meta.modified().ok(),
        }))
    }

    /// Whether the file seen as `now` is surely the one seen as this, unchanged.
    fn is(&self, now: &Self) -> bool {
        self.file.is_some() && self == now
    }
}

/// The volume and number of the file `path`, whoever has it open.
#[cfg(windows)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    // Its attributes only, which no other program's open file prevents; a link itself, not what it leads to.
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let id = crate::file_tools::windows_replace::file_id(&file).ok()?;
    // A file system without numbers says 0.
    (id.1 != 0).then_some(id)
}

/// Whether both names are of one file, so that a change of one is one of the other.
fn is_link(source: &Path, target: &Path) -> bool {
    let of = |path| Stamp::of(path).ok().flatten().and_then(|stamp| stamp.file);
    of(source).is_some_and(|file| of(target) == Some(file))
}

/// Link or copy the file `source` to `target`, in place of an earlier one. `false`: it was removed or
/// renamed since it was found.
fn bring(source: &Path, target: &Path, link: &Link) -> io::Result<bool> {
    gone(fs::remove_file(target))?;
    let positions = source.extension() == Some(OsStr::new("pos"));
    if !positions && link(source, target).is_ok() {
        return Ok(true);
    }
    match copy(source, target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        other => other.map(|()| true),
    }
}

/// Copy the file `from`, which is no link, to the owner's own file `to`, not while it is masked.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = open(from)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a file", from.display()),
        ));
    }
    let mut target = crate::private::create_file(to)?;
    io::copy(&mut source, &mut target)?;
    // The oldest MCP results go first when there are too many.
    if let Ok(changed) = meta.modified() {
        let _ = target.set_modified(changed);
    }
    Ok(())
}

/// A link is opened itself, or refused.
fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT
        options.custom_flags(0x0020_0000);
    }
    options
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    let file = no_follow(&mut options).open(path)?;
    // Shared with whoever writes the file; a masking of it is waited for.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for as long as `file` lives.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
    }
    Ok(file)
}

#[cfg(test)]
#[path = "output_fork_tests.rs"]
mod tests;

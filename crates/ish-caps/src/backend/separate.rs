//! The tools of a sandbox that is not a folder of this machine, built on the three operations of its backend.
//!
//! Every tool gives the answers of the local one of the same name: the texts, the limits and the matching are the
//! same code or say the same. What differs is told by the documents: a file is read as a whole up to
//! [`READ_FILE_MAX_BYTES`], paths may name any place inside the sandbox, and output comes when a command ends.

use super::path::{absolute, relative_to, split, within};
use super::script::{self, quote, STATE_DIR};
use super::{
    BackendCommand, BackendError, BackendOutput, FileError, SandboxBackend, SandboxPlaces,
    SeparateJobs, Upload,
};
use crate::coding_tools::{
    argument_path, coding_tool_catalog, mutating_call, output_read_descriptor, parameter_list,
    pick_count, pick_number, pick_string, MountedTools, MutatingCall, ToolSelection,
};
use crate::file_tools::{
    apply_edits, edit_summary, format_seconds, image_parts, image_type, read_page, short_id,
    EditSpec, Interrupt, CANCELLED_MESSAGE, EDIT_MAX_BYTES, IMAGE_READ_MAX_BYTES, READ_MAX_LINES,
};
use crate::os_sandbox::{read_capped_line, GREP_LINE_MAX_BYTES};
use crate::output_cap::{cap_view_with_reader, inline_view, OUTPUT_INLINE_LIMIT};
use crate::output_cap::{OUTPUT_HEAD_CHARS, OUTPUT_TAIL_CHARS};
use async_trait::async_trait;
use ish_data_plane::folder_file::Unread;
use ish_data_plane::tool_arguments::{
    own_tool_arguments, BYTE_OFFSET_NAMES, CODE_NAMES, PATH_NAMES, PATTERN_NAMES, TIMEOUT_NAMES,
};
use ish_data_plane::tool_backend::{ToolBackend, ToolCallContext, ToolCallError, ToolOutput};
use ish_data_plane::types::MessagePart;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The largest file `read` fetches from a sandbox.
pub const READ_FILE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// A command's output up to this size is fetched whole to be cut; of a larger one its two ends are.
const OUTPUT_FETCH_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// How long a file operation may take in the sandbox.
const FILE_WORK: Duration = Duration::from_secs(120);
/// How long past its timeout a command's end is waited for.
const END_GRACE: Duration = Duration::from_secs(10);
/// How long the ending of a command may take before the sandbox is started again.
/// The script that ends a command waits two seconds after it asked and up to another two around that; a
/// provider's sandbox takes its own time to start it.
const END_WORK: Duration = Duration::from_secs(15);
/// A longer command is uploaded instead of being passed on as an argument.
const COMMAND_ARGUMENT_MAX: usize = 64 * 1024;

/// What a [`SeparateSandbox`] is made with beside its places.
#[derive(Clone, Debug)]
pub struct SeparateSettings {
    /// Where relative paths and commands start: an absolute path inside the sandbox.
    pub working_dir: String,
    /// The timeout, in seconds, of a command without its own.
    pub default_timeout: Option<f64>,
    /// Folders beside the working one a session may start in: the ones the application put there.
    pub folders: Vec<String>,
}

/// The last changes of `write` and `edit`, each with the session it belongs to.
type Changes = VecDeque<(Option<String>, FileChange)>;

/// A sandbox behind a backend. Copies share its places and jobs.
#[derive(Clone, Debug)]
pub struct SeparateSandbox {
    places: Arc<dyn SandboxPlaces>,
    jobs: SeparateJobs,
    settings: SeparateSettings,
    output_reader_name: Option<String>,
    changes: Arc<parking_lot::Mutex<Changes>>,
    /// The session of work that belongs to none by itself.
    session: Option<String>,
}

/// What `write` or `edit` did to a small text file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    /// Its path inside the sandbox.
    path: String,
    /// `None`: there was no such file.
    pub old_text: Option<String>,
    pub new_text: String,
}

/// A change is noted for texts up to this size, and the newest [`CHANGES_KEPT`] wait to be asked for.
const CHANGE_MAX_BYTES: usize = 1024 * 1024;
const CHANGES_KEPT: usize = 32;

/// Why an operation of a separate sandbox did not work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeparateError {
    /// The sandbox itself.
    Backend(BackendError),
    /// The call: what a local tool would answer as its error.
    Call(String),
}

impl SeparateError {
    pub fn message(&self) -> &str {
        match self {
            SeparateError::Backend(error) => error.message(),
            SeparateError::Call(text) => text,
        }
    }

    /// The stable code of an error that has one of its own.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            SeparateError::Backend(error) => error.code(),
            SeparateError::Call(_) => None,
        }
    }
}

impl std::fmt::Display for SeparateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl From<BackendError> for SeparateError {
    fn from(error: BackendError) -> Self {
        SeparateError::Backend(error)
    }
}

impl From<String> for SeparateError {
    fn from(text: String) -> Self {
        SeparateError::Call(text)
    }
}

type Result<T, E = SeparateError> = std::result::Result<T, E>;

fn fail<T>(text: impl Into<String>) -> Result<T> {
    Err(SeparateError::Call(text.into()))
}

/// What a path names inside the sandbox.
enum Kind {
    File(u64),
    Directory,
    Special,
    Denied,
    Missing,
}

/// The text of a tool and how much of its output that is.
#[derive(Debug, Default)]
pub(super) struct Told {
    pub(super) text: String,
    raw_bytes: u64,
    omitted_chars: u64,
}

impl SeparateSandbox {
    pub fn new(places: Arc<dyn SandboxPlaces>, settings: SeparateSettings) -> Result<Self, String> {
        let working_dir = super::path::checked("working_dir", &settings.working_dir)?;
        let mut folders = vec![working_dir.clone()];
        for folder in &settings.folders {
            folders.push(super::path::checked("a folder", folder)?);
        }
        Ok(SeparateSandbox {
            places,
            jobs: SeparateJobs::default(),
            settings: SeparateSettings {
                working_dir,
                folders,
                ..settings
            },
            output_reader_name: None,
            changes: Arc::default(),
            session: None,
        })
    }

    /// This sandbox for a program that has one conversation and no session host: its work belongs to `session`, which works
    /// in `folders`, its working folder first.
    pub fn of_session(mut self, session: &str, folders: &[String]) -> Result<Self, String> {
        let first = folders.first().ok_or("a session works in a folder")?;
        self.settings.working_dir = self.inside(first)?;
        self.session = Some(session.to_string());
        Self::session_opened(std::slice::from_ref(&self), session, folders);
        Ok(self)
    }

    /// The session the running work belongs to.
    fn session_now(&self) -> Option<String> {
        let owner = crate::jobs::current_job_owner().map(|owner| owner.id);
        owner.or_else(|| self.session.clone())
    }

    /// Notes what a tool call of this session did, for who shows the change.
    fn note_change(&self, path: &str, old_text: Option<String>, new_text: &str) {
        let small = |text: &str| text.len() <= CHANGE_MAX_BYTES;
        let Ok(path) = self.resolve(path) else { return };
        if !small(new_text) || !old_text.as_deref().is_none_or(small) {
            return;
        }
        let mut changes = self.changes.lock();
        if changes.len() == CHANGES_KEPT {
            changes.pop_front();
        }
        let change = FileChange {
            path,
            old_text,
            new_text: new_text.to_string(),
        };
        changes.push_back((self.session_now(), change));
    }

    /// The change the last finished `write` or `edit` of `path` (from the folder `cwd`) made in `session`. It is known
    /// from the call itself: nobody looks for the file again, least of all on this machine.
    pub fn take_change(&self, session: &str, cwd: Option<&str>, path: &str) -> Option<FileChange> {
        let folder = cwd.unwrap_or(self.working_dir());
        let path = absolute(folder, path).ok()?;
        let mut changes = self.changes.lock();
        let at = changes
            .iter()
            .position(|(owner, change)| owner.as_deref() == Some(session) && change.path == path)?;
        changes.remove(at).map(|(_, change)| change)
    }

    pub fn jobs(&self) -> &SeparateJobs {
        &self.jobs
    }

    /// Where relative paths and commands start.
    pub fn working_dir(&self) -> &str {
        &self.settings.working_dir
    }

    /// This sandbox with relative paths and commands starting in `folder`.
    pub fn with_working_dir(mut self, folder: &str) -> Result<Self, String> {
        self.settings.working_dir = absolute(&self.settings.working_dir, folder)?;
        Ok(self)
    }

    /// The folder a session that asks for `cwd` works in: an absolute path in the working folder or in a folder the
    /// application put into the sandbox. `cwd` names a place inside, never one of this machine.
    ///
    /// With the workspace mounted it is the other way round: `cwd` is a folder of this machine, and stays as it is.
    pub fn session_folder(&self, cwd: &str) -> Result<String, String> {
        if self.places.mounts_workspace() {
            return self.places.workspace_folder(cwd).map(|_| cwd.to_string());
        }
        let folder = super::path::checked("cwd", cwd)?;
        let folders = &self.settings.folders;
        if folders.iter().any(|allowed| within(allowed, &folder)) {
            return Ok(folder);
        }
        Err(format!(
            "cwd '{cwd}' is a path inside the sandbox and must lie in {}",
            folders.join(" or ")
        ))
    }

    /// The name inside of the folder [`Self::session_folder`] gave.
    pub fn inside(&self, folder: &str) -> Result<String, String> {
        if self.places.mounts_workspace() {
            self.places.workspace_folder(folder)
        } else {
            Ok(folder.to_string())
        }
    }

    /// The folders of this machine that a session with `folders` has, each by its name inside and its name here.
    pub fn host_names(&self, session: &str, folders: &[String]) -> Vec<(String, String)> {
        let mut names = Vec::new();
        if self.places.mounts_workspace() {
            let own = folders.iter().cloned();
            names.extend(own.filter_map(|own| Some((self.inside(&own).ok()?, own))));
        }
        for mount in self.places.mounts(Some(session)) {
            if !names.iter().any(|(inside, _)| *inside == mount.target) {
                names.push((mount.target, mount.source.to_string_lossy().into_owned()));
            }
        }
        names
    }

    /// Whether the folders of a session are named as this machine names them.
    pub fn mounts_workspace(&self) -> bool {
        self.places.mounts_workspace()
    }

    /// Whether commands may reach a network; `true` where ish cannot tell.
    pub fn may_reach_network(&self) -> bool {
        self.places.may_reach_network()
    }

    /// What confines the commands of `session`, as far as ish knows.
    pub fn confinement(&self, session: Option<&str>) -> ish_data_plane::events::SandboxState {
        self.places.confinement(session)
    }

    /// What confines each of its commands.
    pub fn own_confinement(&self) -> ish_data_plane::events::CallConfinement {
        let state = self.confinement(self.session_now().as_deref());
        ish_data_plane::events::CallConfinement {
            files: state.files,
            network: state.network,
        }
    }

    /// Whether each session has a sandbox of its own.
    pub fn per_session(&self) -> bool {
        self.places.per_session()
    }

    /// The folders and files of this machine the sandbox of `session` has.
    pub fn mounts(&self, session: Option<&str>) -> Vec<super::Mount> {
        self.places.mounts(session)
    }

    /// Names the tool of the run that reads a stored output.
    pub fn with_output_reader_name(mut self, reader: impl Into<String>) -> Self {
        self.output_reader_name = Some(reader.into());
        self
    }

    /// The first `most` bytes of the regular file `name` stands for, from the working folder, when it lies in that
    /// folder once every link is resolved: [`ish_data_plane::folder_file::read_in`] for the files of this sandbox.
    pub async fn file_in_folder(
        &self,
        name: &str,
        most: usize,
    ) -> Result<std::result::Result<Vec<u8>, Unread>, SeparateError> {
        let body = script::file_in_folder(&self.settings.working_dir, name, most);
        let (status, bytes) = Self::capture(self.place().as_ref(), &body, most as u64).await?;
        Ok(match status {
            0 => Ok(bytes),
            script::ABSENT => Err(Unread::Absent),
            script::NO_TARGET => Err(Unread::NoTarget),
            script::OUTSIDE => Err(Unread::Outside),
            script::NOT_REGULAR => Err(Unread::NotRegular),
            _ => Err(Unread::Failed(std::io::ErrorKind::Other)),
        })
    }

    /// `path` as an absolute path inside the sandbox.
    pub fn resolve(&self, path: &str) -> Result<String, String> {
        absolute(&self.settings.working_dir, path)
    }

    pub fn default_timeout(&self) -> Option<f64> {
        self.settings.default_timeout
    }

    /// `session` opens with these sandboxes and `folders`, its working folder first: at its first opening each sandbox is
    /// noted, and nothing is started.
    pub fn session_opened(sandboxes: &[SeparateSandbox], session: &str, folders: &[String]) {
        let places = || sandboxes.iter().map(|sandbox| &sandbox.places);
        places()
            .filter(|places| places.mounts_workspace())
            .for_each(|places| places.set_workspace(session, folders));
        // Later, one that is not known has other options now: its first use says that the files are gone.
        if !places().any(|places| places.knows_session(session)) {
            places().for_each(|places| places.note_session(session));
        }
    }

    /// The session ended for good.
    pub async fn close_session(&self, session: &str) -> Vec<String> {
        if self.places.per_session() {
            let left = self.places.close_session(session).await;
            self.jobs.sandbox_removed(session);
            left
        } else {
            self.jobs.end_owned(session).await;
            Vec::new()
        }
    }

    /// Which of the jobs `ids` an earlier process noted run in the sandbox of `session`; `None` when it gives no
    /// answer.
    pub async fn running_jobs(&self, session: &str, ids: &[String]) -> Option<Vec<String>> {
        let place = self.places.place(Some(session));
        let calls: Vec<String> = ids
            .iter()
            .filter_map(|id| id.strip_prefix("job-").map(str::to_string))
            .collect();
        let running = super::jobs::running_calls(place.as_ref(), &calls).await?;
        Some(running.iter().map(|call| format!("job-{call}")).collect())
    }

    /// Takes on the jobs an earlier process left in the sandbox of `session`; the ids of those that still run.
    /// `or_in`: the other sandboxes that may have them instead, when none of these gave an answer.
    pub async fn adopt_jobs(
        &self,
        session: &str,
        jobs: Vec<crate::jobs::JobInfo>,
        or_in: &[SeparateSandbox],
    ) -> Vec<String> {
        let places: Vec<_> = std::iter::once(self)
            .chain(or_in)
            .map(|sandbox| sandbox.places.place(Some(session)))
            .collect();
        for job in jobs {
            self.jobs.adopt(places.clone(), job);
        }
        let running = |job: &crate::jobs::JobInfo| {
            job.owner.as_deref() == Some(session) && job.state != crate::jobs::JobState::Exited
        };
        let jobs = self.jobs.jobs().await;
        jobs.into_iter().filter(running).map(|job| job.id).collect()
    }

    /// The session is put aside and may come back.
    pub async fn rest_session(&self, session: &str) {
        self.places.rest_session(session).await;
    }

    /// Removes the sandbox. Returns what could not be removed.
    pub async fn close(&self) -> Vec<String> {
        self.places.close().await
    }

    /// What the system text says about where the tools work.
    pub fn prompt_note(&self) -> String {
        let mut note = format!(
            "Your commands and file tools run in a sandbox, apart from the user's machine. Its working folder is `{}`.",
            self.working_dir()
        );
        for sentence in self.places.about(self.session_now().as_deref()) {
            note.push(' ');
            note.push_str(&sentence);
        }
        note
    }

    /// The place this work belongs to, for a test that asks it directly.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn backend(&self) -> Arc<dyn SandboxBackend> {
        self.place()
    }

    /// The sandbox of the session this work belongs to.
    pub(super) fn place(&self) -> Arc<dyn SandboxBackend> {
        self.places.place(self.session_now().as_deref())
    }

    fn reader(&self) -> &str {
        self.output_reader_name.as_deref().unwrap_or("read")
    }

    // ---- the application's own operations ------------------------------------------------

    /// Writes files; one answer per file, in order. A path that is not absolute names no place in the sandbox.
    pub async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        let places = |files: Vec<Upload>| async move { self.place().upload_files(files).await };
        sorted(files, |file: &Upload| &file.path, places).await
    }

    /// Reads files; one answer per path, in order.
    pub async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        let places = |paths: Vec<String>| async move { self.place().download_files(paths).await };
        sorted(paths, |path: &String| path, places).await
    }

    // ---- shell texts -----------------------------------------------------------------------

    pub(super) async fn run(
        place: &dyn SandboxBackend,
        text: String,
        timeout: Duration,
    ) -> Result<BackendOutput> {
        Ok(place
            .execute(BackendCommand {
                command: text,
                timeout,
            })
            .await?)
    }

    /// The error of a sandbox that ran a shell text without the answer it ends with.
    fn unanswered(done: &BackendOutput) -> SeparateError {
        let said: String = done.output.trim().chars().take(500).collect();
        SeparateError::Backend(BackendError::Failed(format!(
            "the sandbox did not run the command as expected (status {}): {}",
            done.exit_code,
            if said.is_empty() { "no output" } else { &said }
        )))
    }

    /// Runs `body` and answers with its status and everything it wrote.
    pub(super) async fn capture(
        place: &dyn SandboxBackend,
        body: &str,
        most: u64,
    ) -> Result<(i32, Vec<u8>)> {
        let (id, mark) = (short_id(), short_id());
        let ran = Self::run(place, script::capture(&mark, &id, body), FILE_WORK).await;
        let answered = ran.and_then(|done| {
            let answer = script::answer(&mark, &done.output);
            let ended = answer
                .as_ref()
                .and_then(|answer| Self::ended(&answer.lines));
            match ended {
                Some(ended) => Ok((ended, done)),
                None => Err(Self::unanswered(&done)),
            }
        });
        let ((status, size), done) = match answered {
            Ok(answered) => answered,
            Err(error) => {
                // Its program may still run and write.
                let stop = script::end(&short_id(), &id);
                let _ = Self::run(place, stop, FILE_WORK).await;
                let _ = Self::run(place, script::discard(&id), FILE_WORK).await;
                return Err(error);
            }
        };
        let answer = script::answer(&mark, &done.output).ok_or_else(|| Self::unanswered(&done))?;
        if size <= script::INLINE_BYTES && !done.truncated {
            return Ok((status, answer.rest.as_bytes().to_vec()));
        }
        let store = script::store(&id);
        let fetched = if size <= most {
            Self::fetch(place, &store).await
        } else {
            fail(format!(
                "the answer of the sandbox is {size} bytes, more than {most}; ask for less"
            ))
        };
        let _ = Self::run(place, format!("rm -f {}", quote(&store)), FILE_WORK).await;
        Ok((status, fetched?))
    }

    /// `done STATUS SIZE` among the lines of an answer.
    fn ended(lines: &[&str]) -> Option<(i32, u64)> {
        let mut words = lines
            .iter()
            .find_map(|line| line.strip_prefix("done "))?
            .split_whitespace();
        Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
    }

    async fn fetch(place: &dyn SandboxBackend, path: &str) -> Result<Vec<u8>> {
        match place
            .download_files(vec![path.to_string()])
            .await?
            .into_iter()
            .next()
        {
            Some(Ok(bytes)) => Ok(bytes),
            Some(Err(error)) => fail(format!("could not read '{path}': {error}")),
            None => fail(format!(
                "could not read '{path}': the sandbox gave no answer"
            )),
        }
    }

    /// Runs `body`, which answers with `say`, and returns what it said.
    async fn ask(place: &dyn SandboxBackend, body: &str) -> Result<Vec<String>> {
        let id = short_id();
        let done = Self::run(place, script::ask(&id, body), FILE_WORK).await?;
        let answer = script::answer(&id, &done.output).ok_or_else(|| Self::unanswered(&done))?;
        Ok(answer.lines.iter().map(|line| line.to_string()).collect())
    }

    async fn kind(place: &dyn SandboxBackend, path: &str) -> Result<Kind> {
        let said = Self::ask(
            place,
            &format!(
                r#"p={}
if [ -d "$p" ]; then say dir
elif [ -f "$p" ] && [ -r "$p" ]; then say file $(wc -c <"$p")
elif [ -f "$p" ]; then say denied
elif [ -e "$p" ]; then say special
else say missing; fi"#,
                quote(path)
            ),
        )
        .await?;
        let said = said.first().map(String::as_str).unwrap_or_default();
        Ok(match said {
            "dir" => Kind::Directory,
            "special" => Kind::Special,
            "denied" => Kind::Denied,
            "missing" => Kind::Missing,
            other => match other
                .strip_prefix("file ")
                .and_then(|n| n.trim().parse().ok())
            {
                Some(size) => Kind::File(size),
                None => return fail(format!("the sandbox did not say what '{path}' is")),
            },
        })
    }

    /// The bytes of the regular file `path` names, at most `most`; `too_big` words the refusal of a larger one.
    async fn file(
        &self,
        path: &str,
        most: u64,
        too_big: impl Fn(u64) -> String,
    ) -> Result<Vec<u8>> {
        let resolved = self.resolve(path)?;
        let place = self.place();
        match Self::kind(place.as_ref(), &resolved).await? {
            Kind::File(size) if size > most => fail(too_big(size)),
            Kind::File(_) => {
                let bytes = Self::fetch(place.as_ref(), &resolved).await?;
                if bytes.len() as u64 > most {
                    return fail(too_big(bytes.len() as u64));
                }
                Ok(bytes)
            }
            Kind::Directory => fail(format!("'{path}' is a directory; use ls or glob.")),
            Kind::Special => fail(format!(
                "'{path}' is a special file, not a regular file; only regular files can be read."
            )),
            Kind::Denied => fail(format!("could not read '{path}': permission denied")),
            Kind::Missing => fail(missing(path)),
        }
    }

    /// Writes `content` to `path`, whose parent folders are made. It is written beside and takes the place of the
    /// file at once, with the mode and owner that had, so a full disk or a call that is cut short leaves the file as it
    /// was. Where that cannot be done (a link, a file mounted by itself or with a second name, a folder the user cannot
    /// write in) it is written in place. `read`: what the content was made from; a file that is another one by now is
    /// left alone. A write of another program that lands after the last check is still overwritten ([`script::put`]).
    async fn put(&self, path: &str, content: &[u8], read: Option<&[u8]>) -> Result<Written> {
        let resolved = self.resolve(path)?;
        let place = self.place();
        let id = short_id();
        let sent = format!("{STATE_DIR}/up-{id}");
        let uploaded = place
            .upload_files(vec![Upload {
                path: sent.clone(),
                content: content.to_vec(),
            }])
            .await?;
        if let Some(Err(error)) = uploaded.first() {
            return fail(format!("could not write '{path}': {error}"));
        }
        let folder = split(&resolved).0;
        let beside = format!("{}/.ish-{id}", folder.trim_end_matches('/'));
        let said = Self::ask(
            place.as_ref(),
            &script::put(
                &resolved,
                &sent,
                folder,
                &beside,
                read.map(script::checksum),
            ),
        )
        .await?;
        match said.first().map(String::as_str).unwrap_or_default() {
            "ok" => Ok(Written::Whole),
            "inplace" => Ok(Written::InPlace),
            "changed" => fail(format!(
                "'{path}' was changed by something else since it was read, so nothing was written. Read it again."
            )),
            "dir" => fail(format!("'{path}' is a directory.")),
            "special" => fail(format!(
                "'{path}' is a special file, not a regular file; only regular files can be written."
            )),
            other => match other.strip_prefix("lost ") {
                Some(why) => fail(format!(
                    "could not write '{path}': {why}. The file is damaged, and what it held is in {sent}.old in the sandbox."
                )),
                None => fail(format!(
                    "could not write '{path}': {}",
                    other.strip_prefix("failed ").unwrap_or(other)
                )),
            },
        }
    }

    // ---- the tools ---------------------------------------------------------------------------

    /// The timeout, in seconds, of a `bash` call that asked for `requested`.
    fn bash_timeout(&self, requested: Option<f64>) -> Result<Duration> {
        let seconds = requested
            .or(self.settings.default_timeout)
            .unwrap_or(crate::shell::DEFAULT_BASH_TIMEOUT_SECONDS);
        if !seconds.is_finite() || seconds <= 0.0 {
            return fail("timeout must be a positive number of seconds");
        }
        Duration::try_from_secs_f64(seconds.min(crate::shell::MAX_BASH_TIMEOUT_SECONDS))
            .map_err(|e| SeparateError::Call(format!("invalid timeout: {e}")))
    }

    /// `bash`: the command's output with the notes the local tool gives.
    pub async fn tool_bash(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<String> {
        self.bash(command, timeout, cwd)
            .await
            .map(|(told, _)| told.text)
    }

    /// One command as `Sandbox.execute` answers it: its output (cut as `bash`'s is), its status (`None` when the
    /// timeout ended it).
    pub async fn execute(
        &self,
        command: &str,
        timeout: Option<f64>,
    ) -> Result<(String, Option<i32>)> {
        let run = self.command(command, timeout, None).await?;
        Ok((self.warned(run.told.text), run.exit_code))
    }

    async fn bash(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<(Told, Option<i32>)> {
        let started = Instant::now();
        let mut run = self.command(command, timeout, cwd).await?;
        let took = started.elapsed().as_secs_f64();
        let mut notes = Vec::new();
        match run.exit_code {
            None => {
                notes.push(format!(
                    "[timed out after {} s; stopped the call's process group — the output above is what it printed so far]",
                    format_seconds(run.timeout.as_secs_f64())
                ));
                if !run.left.is_empty() {
                    notes.push(format!("[still running: processes {:?}]", run.left));
                }
            }
            Some(0) => {}
            Some(code) => notes.push(format!("[exit code {code}]")),
        }
        if let Some((pid, path)) = &run.background {
            notes.push(format!(
                "[still running in the background: pid {pid}; its output goes on in {path}]"
            ));
        }
        if run.restarted {
            notes.push("[the command did not end, so the sandbox was started again: its files are kept, its background jobs ended]".into());
        }
        if took >= 30.0 {
            notes.push(format!("[took {} s]", took.round() as u64));
        }
        run.told.text = self.warned(std::mem::take(&mut run.told.text));
        let text = &mut run.told.text;
        if !notes.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&notes.join("\n"));
        }
        Ok((run.told, run.exit_code))
    }

    /// `text` with the warnings the sandbox has for its next answer.
    fn warned(&self, mut text: String) -> String {
        for notice in self.place().notices() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&notice);
        }
        text
    }

    /// Runs `command` to its end, its timeout or the drop of this future; the last two end it inside the sandbox.
    async fn command(&self, command: &str, timeout: Option<f64>, cwd: Option<&str>) -> Result<Ran> {
        if command.trim().is_empty() {
            return fail("command must not be empty");
        }
        if command.contains('\0') {
            return fail("command must not hold a NUL character");
        }
        let timeout = self.bash_timeout(timeout)?;
        let named = cwd.filter(|c| !c.trim().is_empty());
        let folder = self.resolve(named.unwrap_or("."))?;
        let place = self.place();
        // The mark of the answer is another word than the names of the files, which the command could read.
        let (id, mark) = (short_id(), short_id());
        let mut text = command.to_string();
        if command.len() > COMMAND_ARGUMENT_MAX {
            let path = script::command_path(&id);
            let content = command.as_bytes().to_vec();
            let sent = place
                .upload_files(vec![Upload {
                    path: path.clone(),
                    content,
                }])
                .await?;
            if let Some(Err(error)) = sent.first() {
                return fail(format!("could not send the command: {error}"));
            }
            text = format!(". {}", quote(&path));
        }
        let mut guard = EndOnDrop {
            place: Some(place.clone()),
            id: id.clone(),
        };
        let mut work = Box::pin(Self::run(
            place.as_ref(),
            script::bash(&mark, &id, &text, &folder),
            timeout + END_GRACE,
        ));
        let mut left = Vec::new();
        let mut timed_out = false;
        let mut restarted = false;
        let done = tokio::select! {
            done = &mut work => Some(done),
            _ = tokio::time::sleep(timeout) => {
                timed_out = true;
                let ended = end_or_restart(place.as_ref(), &id).await;
                // Tried once, whatever came of it.
                guard.disarm();
                (left, restarted) = ended.map_err(|e| {
                    e.after("the command ran past its timeout and could not be ended: ")
                })?;
                if restarted {
                    None
                } else {
                    tokio::time::timeout(END_GRACE, &mut work).await.ok()
                }
            }
        };
        drop(work);
        let Some(done) = done else {
            guard.disarm();
            // Ended, but what runs commands there did not notice: the output is read from its file.
            let told = self
                .stored_output(place.as_ref(), &script::output_path(&id))
                .await?;
            return Ok(Ran {
                told,
                exit_code: None,
                timeout,
                left,
                restarted,
                background: None,
            });
        };
        // Without the end of its answer the command may go on there, listed nowhere: it is ended, as at its timeout.
        let done = done.and_then(|done| {
            let complete = script::answer(&mark, &done.output).is_some_and(|answer| {
                Self::ended(&answer.lines).is_some()
                    || answer.lines.iter().any(|line| line.starts_with("fail "))
            });
            complete
                .then_some(())
                .ok_or_else(|| Self::unanswered(&done))?;
            Ok(done)
        });
        let done = match done {
            Ok(done) => done,
            // A sandbox that is not there runs nothing, and asking it would make a new one.
            Err(
                error
                @ SeparateError::Backend(BackendError::Gone(_) | BackendError::Unavailable(_)),
            ) => {
                guard.disarm();
                return Err(error);
            }
            Err(error) => {
                if !timed_out {
                    let ended = end_or_restart(place.as_ref(), &id).await;
                    // Tried once, whatever came of it.
                    guard.disarm();
                    return Err(match (error, ended) {
                        (SeparateError::Backend(error), Ok((_, true))) => error.after(
                            "the command could not be ended, so the sandbox was started again (its files are kept, \
                             its background jobs ended): ",
                        )
                        .into(),
                        (SeparateError::Backend(error), Ok((left, false))) if !left.is_empty() => {
                            error
                                .after(&format!("processes {left:?} are still running: "))
                                .into()
                        }
                        (SeparateError::Backend(error), Err(_)) => error
                            .after("the command may still be running: it could not be ended: ")
                            .into(),
                        (error, _) => error,
                    });
                }
                guard.disarm();
                return Err(error);
            }
        };
        guard.disarm();
        let answer = script::answer(&mark, &done.output).ok_or_else(|| Self::unanswered(&done))?;
        if let Some(why) = answer
            .lines
            .iter()
            .find_map(|line| line.strip_prefix("fail "))
        {
            return fail(match why {
                "cwd" => format!("cwd '{}' is not a directory.", named.unwrap_or(&folder)),
                "group" => "the sandbox has neither `setsid` nor `perl` nor /proc, so a command could not be ended; \
                            nothing was run"
                    .to_string(),
                _ => format!("the sandbox has no folder {STATE_DIR} the command's user can write"),
            });
        }
        let (status, size) = Self::ended(&answer.lines).ok_or_else(|| Self::unanswered(&done))?;
        let stored = script::output_path(&id);
        let told = if size <= script::INLINE_BYTES && !done.truncated {
            self.told(answer.rest.as_bytes(), &stored)
        } else {
            self.stored_output(place.as_ref(), &stored).await?
        };
        let running = answer
            .lines
            .iter()
            .filter_map(|line| line.strip_prefix("job "))
            .find_map(|line| {
                let (pid, command) = line.split_once(' ').unwrap_or((line, ""));
                Some((pid.parse::<u32>().ok()?, command.trim()))
            });
        let background = running.filter(|_| !timed_out).map(|(pid, line)| {
            let shown = if line.is_empty() { command } else { line };
            self.jobs.note(place.clone(), &id, pid, shown);
            (pid, stored)
        });
        Ok(Ran {
            told,
            exit_code: (!timed_out).then_some(status),
            timeout,
            left,
            restarted: false,
            background,
        })
    }

    /// The view of raw output that is stored at `path` in the sandbox.
    fn told(&self, raw: &[u8], path: &str) -> Told {
        let view = inline_view(raw);
        let chars = view.chars().count();
        Told {
            text: cap_view_with_reader(&view, std::path::Path::new(path), self.reader()),
            raw_bytes: raw.len() as u64,
            omitted_chars: if chars > OUTPUT_INLINE_LIMIT {
                (chars - OUTPUT_HEAD_CHARS - OUTPUT_TAIL_CHARS) as u64
            } else {
                0
            },
        }
    }

    /// The view of the output file `path`: of one too large to fetch, its two ends.
    async fn stored_output(&self, place: &dyn SandboxBackend, path: &str) -> Result<Told> {
        let size = match Self::kind(place, path).await? {
            Kind::File(size) => size,
            _ => return Ok(Told::default()),
        };
        if size <= OUTPUT_FETCH_MAX_BYTES {
            return Ok(self.told(&Self::fetch(place, path).await?, path));
        }
        let ends = 128 * 1024;
        let (_, head) =
            Self::capture(place, &format!("head -c {ends} {}", quote(path)), 2 * ends).await?;
        let (_, tail) =
            Self::capture(place, &format!("tail -c {ends} {}", quote(path)), 2 * ends).await?;
        let (head, tail) = (inline_view(&head), inline_view(&tail));
        let head: String = head.chars().take(OUTPUT_HEAD_CHARS).collect();
        let skip = tail.chars().count().saturating_sub(OUTPUT_TAIL_CHARS);
        let tail: String = tail.chars().skip(skip).collect();
        let omitted = size.saturating_sub((head.len() + tail.len()) as u64);
        // Of all of it, which is not fetched: the sandbox's own checksum.
        let (_, checksum) = Self::capture(place, &format!("cksum < {}", quote(path)), 256).await?;
        crate::output_cap::note_stored(path, &checksum);
        Ok(Told {
            text: format!(
                "{head}\n[… {omitted} bytes omitted; full output: {path} — use grep, sed -n or {} with offset to see more]\n{tail}",
                self.reader()
            ),
            raw_bytes: size,
            omitted_chars: omitted,
        })
    }

    /// `text` as a tool answers it: a long one is stored in the sandbox and cut.
    async fn store_and_cap(&self, tool: &str, text: String) -> Result<Told> {
        let view = inline_view(text.as_bytes());
        if view.chars().count() <= OUTPUT_INLINE_LIMIT {
            return Ok(Told {
                raw_bytes: 0,
                omitted_chars: 0,
                text: view,
            });
        }
        let path = format!("{STATE_DIR}/{tool}-{}.out", short_id());
        self.put(&path, text.as_bytes(), None).await?;
        Ok(self.told(text.as_bytes(), &path))
    }

    /// `read`, with a stored output's path as with any other.
    pub async fn tool_read(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<Vec<MessagePart>> {
        let bytes = self
            .file(path, READ_FILE_MAX_BYTES, |size| {
                format!("'{path}' is {size} bytes; read opens files of at most {READ_FILE_MAX_BYTES} bytes here (use bash for larger ones).")
            })
            .await?;
        if let Some(mime) = image_type(&bytes[..bytes.len().min(32)]) {
            if bytes.len() as u64 > IMAGE_READ_MAX_BYTES {
                return fail(format!(
                    "'{path}' is a {mime} image of {} bytes; images over {IMAGE_READ_MAX_BYTES} bytes are not read.",
                    bytes.len()
                ));
            }
            let (text, media_type, data) = image_parts(path, mime, &bytes)?;
            return Ok(vec![
                MessagePart::text(text),
                MessagePart::image(media_type, data),
            ]);
        }
        let page = read_page(
            std::io::Cursor::new(bytes),
            path,
            offset,
            limit,
            byte_offset,
        )?;
        Ok(vec![MessagePart::text(page)])
    }

    pub async fn tool_write(&self, path: &str, content: &str) -> Result<String> {
        self.refuse_hidden(path, content).await?;
        let before = match crate::jobs::current_job_owner() {
            Some(_) => self.text_before(path).await?,
            None => None,
        };
        let written = self.put(path, content.as_bytes(), None).await?;
        if let Some(old_text) = before {
            self.note_change(path, old_text, content);
        }
        Ok(format!(
            "Wrote {} bytes ({} lines) to {path}.{}",
            content.len(),
            content.lines().count(),
            written.note()
        ))
    }

    /// Refuses a `write` that would replace what was hidden from the model ([`crate::hidden_text`]).
    async fn refuse_hidden(&self, path: &str, content: &str) -> Result<()> {
        if crate::hidden_text::marks(content) == 0 {
            return Ok(());
        }
        let resolved = self.resolve(path)?;
        let place = self.place();
        // What cannot be read has no mark that is known of.
        let held = match Self::kind(place.as_ref(), &resolved).await? {
            Kind::File(_) => match Self::fetch(place.as_ref(), &resolved).await {
                Ok(bytes) => crate::hidden_text::marks_in(&bytes[..]).unwrap_or(0),
                Err(SeparateError::Call(_)) => 0,
                Err(error) => return Err(error),
            },
            _ => 0,
        };
        Ok(crate::hidden_text::refuse_write(path, content, held)?)
    }

    /// The text of the file a `write` is about to replace, `Some(None)` when there is none; `None` when it cannot be
    /// shown.
    async fn text_before(&self, path: &str) -> Result<Option<Option<String>>> {
        let resolved = self.resolve(path)?;
        let place = self.place();
        Ok(match Self::kind(place.as_ref(), &resolved).await? {
            Kind::Missing => Some(None),
            Kind::File(size) if size <= CHANGE_MAX_BYTES as u64 => {
                match Self::fetch(place.as_ref(), &resolved).await {
                    Ok(bytes) => String::from_utf8(bytes).ok().map(Some),
                    Err(SeparateError::Call(_)) => None,
                    Err(error) => return Err(error),
                }
            }
            _ => None,
        })
    }

    pub async fn tool_edit(&self, path: &str, edits: &[EditSpec]) -> Result<String> {
        let bytes = self
            .file(path, EDIT_MAX_BYTES, |size| {
                format!("'{path}' is {size} bytes; edit changes files of at most {EDIT_MAX_BYTES} bytes (use bash for larger ones).")
            })
            .await?;
        let original = String::from_utf8(bytes).map_err(|_| {
            SeparateError::Call(format!(
                "'{path}' is not valid UTF-8; edit works on text files."
            ))
        })?;
        let (text, shown) = apply_edits(path, &original, edits, &Interrupt::default())?;
        let read = Some(original.as_bytes());
        let written = self.put(path, text.as_bytes(), read).await?;
        self.note_change(path, Some(original), &text);
        Ok(edit_summary(path, edits.len(), &shown) + written.note())
    }

    pub async fn delete(&self, path: &str, recursive: bool) -> Result<String> {
        let resolved = self.resolve(path)?;
        if within(&resolved, &self.settings.working_dir) {
            return fail(format!(
                "Access denied: '{path}' holds the working folder and is not deleted"
            ));
        }
        let folder = if recursive {
            r#"r=$(rm -rf "$p" 2>&1) && say directory || say failed "$(printf %s "$r" | tr '\n' ' ')""#
        } else {
            r#"r=$(rmdir "$p" 2>&1) && say directory || say failed "$(printf %s "$r" | tr '\n' ' ')""#
        };
        let said = Self::ask(
            self.place().as_ref(),
            &format!(
                r#"p={}
if [ -L "$p" ]; then r=$(rm -f "$p" 2>&1) && say link || say failed "$(printf %s "$r" | tr '\n' ' ')"
elif [ -d "$p" ]; then {folder}
elif [ -e "$p" ]; then r=$(rm -f "$p" 2>&1) && say file || say failed "$(printf %s "$r" | tr '\n' ' ')"
else say missing; fi"#,
                quote(&resolved)
            ),
        )
        .await?;
        Ok(match said.first().map(String::as_str).unwrap_or_default() {
            "missing" => format!("Error: Path '{path}' not found."),
            kind @ ("link" | "file" | "directory") => {
                format!("Successfully deleted {kind} '{path}'.")
            }
            other => format!(
                "Error deleting '{path}': {}",
                other.strip_prefix("failed ").unwrap_or(other)
            ),
        })
    }

    pub async fn ls(&self, path: &str) -> Result<String> {
        let resolved = self.resolve(if path.trim().is_empty() { "." } else { path })?;
        let place = self.place();
        match Self::kind(place.as_ref(), &resolved).await? {
            Kind::Directory => {}
            Kind::Missing => return Ok(format!("Error: Path '{path}' not found.")),
            _ => {
                return Ok(format!(
                    "Error listing path '{path}': it is not a directory"
                ))
            }
        }
        let names = self.names(place.as_ref(), &resolved).await?;
        if names.is_empty() {
            return Ok("(empty directory)".into());
        }
        Ok(names.join("\n"))
    }

    /// The entries of `folder`, sorted, a folder's name with a slash.
    pub(super) async fn names(
        &self,
        place: &dyn SandboxBackend,
        folder: &str,
    ) -> Result<Vec<String>> {
        let body = format!("ls -1Ap {}/", quote(folder));
        let (status, listed) = Self::capture(place, &body, READ_FILE_MAX_BYTES).await?;
        if status != 0 && listed.is_empty() {
            return fail(format!("could not list '{folder}': permission denied"));
        }
        let mut names: Vec<String> = String::from_utf8_lossy(&listed)
            .lines()
            .map(str::to_string)
            .collect();
        names.sort();
        Ok(names)
    }

    // ---- the methods of the `Sandbox` class ----------------------------------------------------

    /// `read_file`: numbered lines, as the local sandbox gives them.
    pub async fn read_file(&self, path: &str, offset: usize, limit: usize) -> Result<String> {
        let missing = missing(path);
        let bytes = match self
            .file(path, READ_FILE_MAX_BYTES, |size| {
                format!("Error: '{path}' is larger than {READ_FILE_MAX_BYTES} bytes ({size}).")
            })
            .await
        {
            Err(SeparateError::Call(text)) if text == missing => {
                return Ok(format!("Error: File '{path}' not found."))
            }
            Err(SeparateError::Call(text)) => return Ok(format!("Error: {text}")),
            other => other?,
        };
        let start = offset.max(1);
        let mut reader = std::io::Cursor::new(bytes);
        let (mut line, mut shown, mut number) = (Vec::new(), Vec::new(), 0usize);
        while number < start.saturating_add(limit).saturating_sub(1) {
            let (more, cut) = read_capped_line(&mut reader, &mut line, GREP_LINE_MAX_BYTES)
                .map_err(|e| SeparateError::Call(e.to_string()))?;
            if !more {
                break;
            }
            number += 1;
            if number >= start {
                let mut text = format!("{number}: {}", String::from_utf8_lossy(&line));
                if cut {
                    text.push_str(&format!(
                        " [… line cut: only its first {GREP_LINE_MAX_BYTES} bytes are shown]"
                    ));
                }
                shown.push(text);
            }
        }
        Ok(if !shown.is_empty() {
            shown.join("\n")
        } else if number > 0 && limit > 0 {
            format!("Error: offset {start} is past the end of '{path}' ({number} lines).")
        } else {
            "(empty file)".into()
        })
    }

    pub async fn write_file(&self, path: &str, content: &str) -> Result<String> {
        match self.put(path, content.as_bytes(), None).await {
            Ok(written) => Ok(format!(
                "Successfully wrote {} characters to '{path}'.{}",
                content.chars().count(),
                written.note()
            )),
            Err(SeparateError::Call(text)) => Ok(format!("Error writing file '{path}': {text}")),
            Err(error) => Err(error),
        }
    }

    /// `edit_file`: replaces the one place `target` occurs in.
    pub async fn edit_file(&self, path: &str, target: &str, replacement: &str) -> Result<String> {
        let missing = missing(path);
        let bytes = match self
            .file(path, EDIT_MAX_BYTES, |_| {
                format!("'{path}' is larger than {EDIT_MAX_BYTES} bytes, the most an edit changes.")
            })
            .await
        {
            Err(SeparateError::Call(text)) if text == missing => {
                return Ok(format!("Error: File '{path}' not found."))
            }
            Err(SeparateError::Call(text)) => return Ok(format!("Error: {text}")),
            other => other?,
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Ok(format!(
                "Error: '{path}' is not valid UTF-8; edit works on text files."
            ));
        };
        let (updated, done) = match crate::os_sandbox::edit_once(path, text, target, replacement) {
            Ok(edited) => edited,
            Err(refused) => return Ok(refused),
        };
        match self.put(path, updated.as_bytes(), Some(&bytes)).await {
            Ok(written) => Ok(done + written.note()),
            Err(SeparateError::Call(text)) => Ok(format!("Error editing file '{path}': {text}")),
            Err(error) => Err(error),
        }
    }

    // ---- mounting --------------------------------------------------------------------------

    /// The built-in tools `selection` mounts, bound to this sandbox.
    pub fn coding_tools(&self, selection: &ToolSelection) -> MountedTools {
        let shared = Arc::new(self.clone());
        MountedTools {
            tools: coding_tool_catalog(selection)
                .into_iter()
                .map(|descriptor| {
                    Arc::new(SeparateTool {
                        sandbox: shared.clone(),
                        descriptor,
                    }) as Arc<dyn ToolBackend>
                })
                .collect(),
            warnings: selection.refused(),
        }
    }

    /// The `read` of stored outputs under `name`.
    pub fn output_reader(&self, name: &str) -> Arc<dyn ToolBackend> {
        let mut descriptor = output_read_descriptor();
        descriptor["name"] = Value::String(name.to_string());
        Arc::new(SeparateTool {
            sandbox: Arc::new(self.clone()),
            descriptor,
        })
    }

    /// Where a search of `path` runs, what it is given as there, and the folder its results are prefixed with when
    /// that is not the working folder.
    pub(super) async fn search_root(
        &self,
        place: &dyn SandboxBackend,
        path: &str,
    ) -> Result<(String, String, Option<String>)> {
        let resolved = self.resolve(if path.trim().is_empty() { "." } else { path })?;
        let working = &self.settings.working_dir;
        if let Some(relative) = relative_to(working, &resolved) {
            return Ok((working.clone(), relative.to_string(), None));
        }
        if let Kind::Directory = Self::kind(place, &resolved).await? {
            return Ok((resolved.clone(), ".".into(), Some(resolved)));
        }
        let (folder, name) = split(&resolved);
        Ok((folder.into(), name.into(), Some(folder.into())))
    }

    /// Whether `path` is a folder, a file, or neither.
    pub(super) async fn is_folder(place: &dyn SandboxBackend, path: &str) -> Result<Option<bool>> {
        Ok(match Self::kind(place, path).await? {
            Kind::Directory => Some(true),
            Kind::File(_) => Some(false),
            _ => None,
        })
    }
}

/// How a command ended.
struct Ran {
    told: Told,
    /// `None`: its timeout ended it.
    exit_code: Option<i32>,
    timeout: Duration,
    /// Processes that survived the timeout.
    left: Vec<u32>,
    /// The command would not end and the sandbox was started again.
    restarted: bool,
    /// A process the command left running, and the file its output goes to.
    background: Option<(u32, String)>,
}

/// Ends call `id`; when it does not end, starts the sandbox again where the backend can. The processes that still
/// run, and whether the sandbox was started again.
async fn end_or_restart(
    place: &dyn SandboxBackend,
    id: &str,
) -> Result<(Vec<u32>, bool), BackendError> {
    let ended = tokio::time::timeout(END_WORK, super::jobs::end_call(place, id)).await;
    if let Ok(Ok(left)) = &ended {
        if left.is_empty() {
            return Ok((Vec::new(), false));
        }
    }
    if place.restart().await? {
        return Ok((Vec::new(), true));
    }
    match ended {
        Ok(Ok(left)) => Ok((left, false)),
        Ok(Err(why)) => Err(why),
        Err(_) => Err(BackendError::Late(
            "the sandbox did not answer in time".into(),
        )),
    }
}

/// What a tool says about a file that is not there.
fn missing(path: &str) -> String {
    format!("'{path}' not found.")
}

/// How [`SeparateSandbox::put`] wrote a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Written {
    Whole,
    InPlace,
}

impl Written {
    fn note(self) -> &'static str {
        match self {
            Self::Whole => "",
            Self::InPlace => " (It could not be replaced as a whole, so it was written in place.)",
        }
    }
}

/// Ends a command inside its sandbox when the call that runs it is dropped.
struct EndOnDrop {
    place: Option<Arc<dyn SandboxBackend>>,
    id: String,
}

#[async_trait::async_trait]
impl ish_data_plane::barrier::ArtifactPlace for SeparateSandbox {
    async fn missing(&self, paths: &[String]) -> std::result::Result<Vec<String>, String> {
        let mut body = String::new();
        for (at, path) in paths.iter().enumerate() {
            if let Ok(path) = self.resolve(path) {
                body.push_str(&format!("[ -e {} ] && echo {at}\n", quote(&path)));
            }
        }
        let place = self.place();
        // A look that failed is made once more; no answer says nothing about the files.
        let look = || Self::capture(place.as_ref(), &body, READ_FILE_MAX_BYTES);
        let found = match look().await {
            Ok(found) => Ok(found),
            Err(_) => look().await,
        };
        let (_, found) = found.map_err(|error| error.message().to_string())?;
        let found = String::from_utf8_lossy(&found);
        let there: std::collections::HashSet<&str> = found.lines().collect();
        let missing = |(at, _): &(usize, &String)| !there.contains(at.to_string().as_str());
        let missing = paths.iter().enumerate().filter(missing);
        Ok(missing.map(|(_, path)| path.clone()).collect())
    }
}

impl EndOnDrop {
    fn disarm(&mut self) {
        self.place = None;
    }
}

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        let (Some(place), Ok(runtime)) = (self.place.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let id = std::mem::take(&mut self.id);
        runtime.spawn(async move {
            let _ = end_or_restart(place.as_ref(), &id).await;
        });
    }
}

/// Hands the items whose path is absolute to `work` and puts its answers back in the order of `items`.
async fn sorted<I, T, F>(
    items: Vec<I>,
    path: impl Fn(&I) -> &String,
    work: impl FnOnce(Vec<I>) -> F,
) -> Result<Vec<Result<T, FileError>>, BackendError>
where
    F: std::future::Future<Output = Result<Vec<Result<T, FileError>>, BackendError>>,
{
    let good: Vec<bool> = items
        .iter()
        .map(|item| path(item).starts_with('/') && !path(item).contains('\0'))
        .collect();
    let mut kept = good.iter();
    let asked: Vec<I> = items
        .into_iter()
        .filter(|_| kept.next() == Some(&true))
        .collect();
    let mut answers = Vec::new();
    if !asked.is_empty() {
        answers = work(asked).await?;
    }
    let mut answers = answers.into_iter();
    let missing = || BackendError::Failed("the sandbox answered about too few files".into());
    good.into_iter()
        .map(|good| match good {
            true => answers.next().ok_or_else(missing),
            false => Ok(Err(FileError::InvalidPath)),
        })
        .collect()
}

/// One built-in tool of a separate sandbox. It hands no path, timeout or result over to another host: the default of
/// [`ToolBackend::delegable_path`] is that there is none.
struct SeparateTool {
    sandbox: Arc<SeparateSandbox>,
    descriptor: Value,
}

impl SeparateTool {
    fn name_str(&self) -> &str {
        self.descriptor["name"].as_str().unwrap_or_default()
    }

    fn bad(&self, problem: &str) -> SeparateError {
        SeparateError::Call(format!(
            "{}: {problem}. Parameters: {}.",
            self.name_str(),
            parameter_list(&self.descriptor["parameters"])
        ))
    }

    async fn run(&self, arguments: Value) -> Result<(Vec<MessagePart>, Told)> {
        let arguments =
            own_tool_arguments(self.name_str(), &self.descriptor["parameters"], arguments)?;
        let sandbox = &self.sandbox;
        let path = || argument_path(&arguments).ok_or_else(|| self.bad("missing 'path'"));
        let folder = || pick_string(&arguments, PATH_NAMES).unwrap_or_else(|| ".".into());
        let pattern =
            || pick_string(&arguments, PATTERN_NAMES).ok_or_else(|| self.bad("missing 'pattern'"));
        let count = |names: &[&str]| pick_count(&arguments, names).map_err(|e| self.bad(&e));
        let text = |text: String| Told {
            text,
            ..Told::default()
        };
        let told = match self.descriptor["operation"].as_str().unwrap_or_default() {
            "sandbox.read" | "sandbox.read_output" => {
                let parts = sandbox
                    .tool_read(
                        &path()?,
                        count(&["offset"])?.unwrap_or(1),
                        count(&["limit"])?.unwrap_or(READ_MAX_LINES),
                        count(BYTE_OFFSET_NAMES)?.unwrap_or(0),
                    )
                    .await?;
                return Ok((parts, Told::default()));
            }
            "sandbox.bash" | "sandbox.write" | "sandbox.edit" => {
                match mutating_call(self.name_str(), &arguments).map_err(|e| self.bad(&e))? {
                    MutatingCall::Bash { command, cwd } => {
                        let timeout = pick_number(&arguments, TIMEOUT_NAMES);
                        sandbox.bash(&command, timeout, cwd.as_deref()).await?.0
                    }
                    MutatingCall::Write { path, content } => {
                        text(sandbox.tool_write(&path, &content).await?)
                    }
                    MutatingCall::Edit { path, edits } => {
                        text(sandbox.tool_edit(&path, &edits).await?)
                    }
                }
            }
            "sandbox.delete" => text(sandbox.delete(&path()?, true).await?),
            "sandbox.ls" => {
                let folder = folder();
                let listed = sandbox.ls(&folder).await?;
                let resolved = sandbox.resolve(&folder)?;
                let shown = if within(sandbox.working_dir(), &resolved)
                    || listed.starts_with('(')
                    || listed.starts_with("Error")
                {
                    listed
                } else {
                    format!("{resolved}:\n{listed}")
                };
                sandbox.store_and_cap("ls", shown).await?
            }
            "sandbox.glob" => {
                let found = sandbox.tool_glob(&pattern()?, &folder()).await?;
                sandbox.store_and_cap("glob", found).await?
            }
            "sandbox.grep" => {
                let case_sensitive = arguments
                    .get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let found = sandbox
                    .tool_grep(&pattern()?, &folder(), case_sensitive)
                    .await?;
                sandbox.store_and_cap("grep", found).await?
            }
            "sandbox.eval_expression" => {
                let code = pick_string(&arguments, CODE_NAMES)
                    .ok_or_else(|| self.bad("missing 'code'"))?;
                text(crate::safe_expression::evaluate(&code))
            }
            other => return fail(format!("Unknown sandbox tool '{other}'")),
        };
        let mut told = told;
        // (`bash` has them already: what is left is of the tools that write files.)
        told.text = sandbox.warned(std::mem::take(&mut told.text));
        Ok((vec![MessagePart::text(told.text.clone())], told))
    }

    async fn output(&self, arguments: Value) -> Result<ToolOutput, ToolCallError> {
        match self.run(arguments).await {
            Ok((parts, told)) => {
                let mut output = ToolOutput::from_parts(parts);
                // The stored output lies in the sandbox: `raw_output_path` names files of this machine only.
                output.raw_bytes = told.raw_bytes;
                output.truncated = told.omitted_chars > 0;
                output.omitted_chars = told.omitted_chars;
                Ok(output)
            }
            // No model can repair a sandbox that is not to be had: the run ends.
            Err(SeparateError::Backend(BackendError::Unavailable(text))) => {
                Err(ToolCallError::sandbox_unavailable(text))
            }
            // A cancelled request ends the run, as a cancelled call of a tool of the application's own does.
            Err(SeparateError::Backend(BackendError::Cancelled(text))) => {
                Err(ToolCallError::cancelled(text))
            }
            Err(error) => Err(ToolCallError::Recoverable(error.to_string())),
        }
    }
}

#[async_trait]
impl ToolBackend for SeparateTool {
    fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        Some(self.sandbox.own_confinement())
    }

    fn name(&self) -> &str {
        self.name_str()
    }

    fn description(&self) -> &str {
        self.descriptor["description"].as_str().unwrap_or_default()
    }

    fn schema_json(&self) -> Option<Value> {
        self.descriptor.get("parameters").cloned()
    }

    fn read_only(&self) -> bool {
        self.descriptor["read_only"].as_bool().unwrap_or(false)
    }

    fn mutates(&self) -> bool {
        self.descriptor["mutates"].as_bool().unwrap_or(true)
    }

    fn own_tool(&self) -> bool {
        true
    }

    fn parallel_safe(&self) -> bool {
        self.descriptor["parallel_safe"].as_bool().unwrap_or(false)
    }

    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        matches!(self.name_str(), "grep" | "glob" | "ls")
            .then(|| self.sandbox.output_reader(self.sandbox.reader()))
    }

    async fn call_parts(
        &self,
        arguments: Value,
        context: ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        let work = self.output(arguments);
        match context.cancellation {
            // Dropping the work ends its command inside the sandbox.
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => Err(ToolCallError::from_legacy(CANCELLED_MESSAGE.to_string())),
                result = work => result,
            },
            None => work.await,
        }
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.run(arguments)
            .await
            .map(|(parts, _)| {
                parts
                    .iter()
                    .filter_map(|part| match part {
                        MessagePart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .map_err(|error| error.to_string())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{FileError, Upload};
    use super::*;

    /// A sandbox that gives up on a slow text and leaves it running, as an engine does whose command line is ended.
    #[derive(Debug)]
    struct GivesUp(std::path::PathBuf, Option<std::path::PathBuf>);

    #[async_trait]
    impl SandboxBackend for GivesUp {
        async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError> {
            let state = self.0.display().to_string();
            let mut shell = tokio::process::Command::new("sh");
            if let Some(programs) = &self.1 {
                shell = tokio::process::Command::new(programs.join("sh"));
                shell.env("PATH", programs);
            }
            // `/tmp/.ish` is where the shell functions look for what was stored
            let text = command.command.replace(script::STATE_DIR, &state);
            let done = shell
                .args(["-c", &text.replace("/tmp/.ish", &state)])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .output();
            let done = tokio::time::timeout(Duration::from_secs(3), done)
                .await
                .map_err(|_| BackendError::Failed("no answer in time".into()))?
                .map_err(|e| BackendError::Failed(e.to_string()))?;
            Ok(BackendOutput {
                output: String::from_utf8_lossy(&done.stdout).into_owned(),
                exit_code: done.status.code().unwrap_or(-1),
                truncated: false,
            })
        }

        async fn upload_files(
            &self,
            _: Vec<Upload>,
        ) -> Result<Vec<Result<(), FileError>>, BackendError> {
            unimplemented!()
        }

        async fn download_files(
            &self,
            _: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn a_program_that_took_too_long_is_stopped_and_its_output_removed() {
        stops_what_took_too_long(None).await;
    }

    /// Where there is neither `setsid` nor `perl` to give the program a session.
    #[tokio::test]
    async fn a_program_is_stopped_without_setsid_and_perl() {
        let dir = tempfile::tempdir().unwrap();
        for name in script::PROGRAMS.split(' ').chain(["sh", "ps"]) {
            let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|folder| folder.join(name))
                .find(|file| file.is_file());
            if let Some(file) = found {
                std::os::unix::fs::symlink(file, dir.path().join(name)).unwrap();
            }
        }
        stops_what_took_too_long(Some(dir.path().into())).await;
    }

    #[derive(Debug)]
    struct OnePlace(Arc<dyn SandboxBackend>);

    #[async_trait]
    impl SandboxPlaces for OnePlace {
        fn place(&self, _: Option<&str>) -> Arc<dyn SandboxBackend> {
            self.0.clone()
        }
        fn per_session(&self) -> bool {
            false
        }
        async fn close_session(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        async fn rest_session(&self, _: &str) {}
        async fn close(&self) -> Vec<String> {
            Vec::new()
        }
    }

    /// The application's function fails before the command's timeout: the command is ended all the same.
    #[tokio::test]
    async fn a_command_whose_answer_never_came_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let noted = dir.path().join("program");
        let place = GivesUp(dir.path().join("state"), None);
        let settings = SeparateSettings {
            working_dir: dir.path().display().to_string(),
            default_timeout: None,
            folders: Vec::new(),
        };
        let sandbox = SeparateSandbox::new(Arc::new(OnePlace(Arc::new(place))), settings).unwrap();
        let command = format!("sleep 30 & echo $! >'{}'; wait", noted.display());
        let error = sandbox.execute(&command, Some(60.0)).await.unwrap_err();
        assert_eq!(error.message(), "no answer in time");
        assert_ended(&noted);
    }

    /// Fails as many texts as its number says, then works.
    #[derive(Debug)]
    struct Fails(usize, std::sync::atomic::AtomicUsize, GivesUp);

    #[async_trait]
    impl SandboxBackend for Fails {
        async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError> {
            let asked = self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if asked < self.0 {
                return Err(BackendError::Failed("the app is away".into()));
            }
            self.2.execute(command).await
        }

        async fn upload_files(
            &self,
            files: Vec<Upload>,
        ) -> Result<Vec<Result<(), FileError>>, BackendError> {
            self.2.upload_files(files).await
        }

        async fn download_files(
            &self,
            paths: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
            self.2.download_files(paths).await
        }
    }

    /// A look for artifacts that fails is made once more; when that fails too, none of them counts as missing.
    #[tokio::test]
    async fn artifacts_that_could_not_be_looked_for_are_not_missing() {
        use ish_data_plane::barrier::ArtifactPlace as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("there"), "x").unwrap();
        let paths = ["there".to_string(), "none".to_string()];
        let look = |failures: usize| {
            let shell = GivesUp(dir.path().join("state"), None);
            let place = Fails(failures, Default::default(), shell);
            let settings = SeparateSettings {
                working_dir: dir.path().display().to_string(),
                default_timeout: None,
                folders: Vec::new(),
            };
            SeparateSandbox::new(Arc::new(OnePlace(Arc::new(place))), settings).unwrap()
        };
        // The first look, its end and its discard fail; the second look works.
        assert_eq!(look(3).missing(&paths).await, Ok(vec!["none".to_string()]));
        assert_eq!(
            look(usize::MAX).missing(&paths).await,
            Err("the app is away".to_string())
        );
    }

    async fn stops_what_took_too_long(programs: Option<std::path::PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let noted = dir.path().join("program");
        let body = format!("sleep 30 & echo $! >'{}'; wait", noted.display());
        let place = GivesUp(state.clone(), programs);
        let error = SeparateSandbox::capture(&place, &body, 1024).await;
        assert!(error.is_err());
        assert_ended(&noted);
        let left: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, Vec::<std::ffi::OsString>::new());
    }

    /// The process whose id `noted` holds has ended.
    fn assert_ended(noted: &std::path::Path) {
        let program = std::fs::read_to_string(noted).unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", program.trim()));
        let ended = match stat {
            Ok(stat) => stat.rsplit_once(") ").is_some_and(|x| x.1.starts_with('Z')),
            Err(_) => std::process::Command::new("kill")
                .args(["-0", program.trim()])
                .status()
                .is_ok_and(|status| !status.success()),
        };
        assert!(ended, "it still runs");
    }
}

//! Where a sandbox's commands run and its files lie.
//!
//! A [`Sandbox`] is one of two things. A [`LocalSandbox`] works in a folder of this machine. A [`SeparateSandbox`]
//! works behind a [`SandboxBackend`]: a container on this machine ([`container`]) or whatever the application
//! supplies. The second kind holds no folder, launcher or job supervisor of this machine, and code that needs one
//! has to ask for the first kind ([`Sandbox::local`]), so a tool of a separate sandbox has nothing to fall back to.
//!
//! A backend supplies three operations. [`SeparateSandbox`] builds every tool on them; the local folder supplies them
//! too and keeps its own tools as the faster form.

pub mod container;
mod engine;
mod jobs;
mod local;
mod path;
mod records;
mod script;
mod search;
mod separate;

pub use container::{ContainerOptions, ContainerPlaces, EngineKind, Mount};
pub use jobs::SeparateJobs;
pub(crate) use jobs::Shared;
pub use separate::{SeparateError, SeparateSandbox, SeparateSettings};

use crate::coding_tools::{MountedTools, ToolSelection};
use crate::os_sandbox::LocalSandbox;
use async_trait::async_trait;
use ish_data_plane::events::{ConfinementBackend, SandboxMode, SandboxState};
use ish_data_plane::tool_backend::ToolBackend;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

/// `folder`, an absolute path inside a sandbox, in its plain form; the error names it as `what`.
pub fn absolute_path(what: &str, folder: &str) -> Result<String, String> {
    path::checked(what, folder)
}

/// Code of an error that says the sandbox cannot be used: its engine is missing or stopped, or it cannot start.
pub const SANDBOX_UNAVAILABLE: &str = "sandbox_unavailable";
/// Code of an error that says the sandbox, with its files, is no longer there.
pub const SANDBOX_GONE: &str = "sandbox_gone";
/// Code of an error that says the work was cancelled.
pub const STREAM_CANCELLED: &str = "stream_cancelled";

/// Why a backend did not do what it was asked. Nothing has run anywhere else instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// There is no sandbox to be had: no engine, an engine that does not answer, an image that does not start.
    Unavailable(String),
    /// The sandbox was there and is not any more. The next use makes a new, empty one.
    Gone(String),
    /// An application's function did not answer in time. Its answer, should it still come, goes nowhere.
    Late(String),
    /// The work was cancelled: an application's function answered so.
    Cancelled(String),
    /// This operation failed.
    Failed(String),
}

impl BackendError {
    /// The stable code of the error, when it has one of its own.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            BackendError::Unavailable(_) => Some(SANDBOX_UNAVAILABLE),
            BackendError::Gone(_) => Some(SANDBOX_GONE),
            BackendError::Late(_) => Some("handler_timeout"),
            BackendError::Cancelled(_) => Some(STREAM_CANCELLED),
            BackendError::Failed(_) => None,
        }
    }

    /// The same error with `before` in front of its text.
    pub(crate) fn after(mut self, before: &str) -> Self {
        let (BackendError::Unavailable(text)
        | BackendError::Gone(text)
        | BackendError::Late(text)
        | BackendError::Cancelled(text)
        | BackendError::Failed(text)) = &mut self;
        text.insert_str(0, before);
        self
    }

    pub fn message(&self) -> &str {
        match self {
            BackendError::Unavailable(text)
            | BackendError::Gone(text)
            | BackendError::Late(text)
            | BackendError::Cancelled(text)
            | BackendError::Failed(text) => text,
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for BackendError {}

/// One command for a backend.
#[derive(Clone, Debug)]
pub struct BackendCommand {
    /// Text for a POSIX shell (`sh -c`).
    pub command: String,
    /// The backend may give up after this long.
    pub timeout: Duration,
}

/// What a command printed (stdout and stderr together) and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendOutput {
    pub output: String,
    pub exit_code: i32,
    /// `output` is not all of it.
    pub truncated: bool,
}

/// Why one file was not read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileError {
    NotFound,
    IsDirectory,
    PermissionDenied,
    InvalidPath,
    Other(String),
}

impl FileError {
    /// The error as an application compares it.
    pub fn word(&self) -> &'static str {
        match self {
            FileError::NotFound => "file_not_found",
            FileError::IsDirectory => "is_directory",
            FileError::PermissionDenied => "permission_denied",
            FileError::InvalidPath => "invalid_path",
            FileError::Other(_) => "failed",
        }
    }

    /// More about the error, when there is more to say than its word.
    pub fn message(&self) -> Option<&str> {
        match self {
            FileError::Other(text) => Some(text),
            _ => None,
        }
    }

    /// The error of `word`; `None` for a word that is not one.
    pub fn from_word(word: &str, message: Option<&str>) -> Option<Self> {
        Some(match word {
            "file_not_found" => FileError::NotFound,
            "is_directory" => FileError::IsDirectory,
            "permission_denied" => FileError::PermissionDenied,
            "invalid_path" => FileError::InvalidPath,
            "failed" => FileError::Other(message.unwrap_or("failed").to_string()),
            _ => return None,
        })
    }
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FileError::NotFound => "no such file",
            FileError::IsDirectory => "it is a directory",
            FileError::PermissionDenied => "permission denied",
            FileError::InvalidPath => "not an absolute path",
            FileError::Other(text) => text,
        })
    }
}

/// One file of an upload: its absolute path and its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upload {
    pub path: String,
    pub content: Vec<u8>,
}

/// What a sandbox has to supply. Every path is absolute. One file that fails fails no other.
#[async_trait]
pub trait SandboxBackend: Send + Sync + Debug {
    /// Runs one command to its end. Another one may be asked for meanwhile.
    async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError>;

    /// Writes files, making the folders they lie in; one answer per file, in order.
    async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError>;

    /// Reads files; one answer per path, in order.
    async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError>;

    /// Warnings about what calls since the last time this was asked did outside the sandbox, for the answer of a
    /// call.
    fn notices(&self) -> Vec<String> {
        Vec::new()
    }

    /// Whether the sandbox runs, asked without starting it: one that does not has no process.
    async fn up(&self) -> Result<bool, BackendError> {
        Ok(true)
    }

    /// Ends every process of the sandbox and keeps its files, for a command that would not end. `false`: this
    /// backend has no such way.
    async fn restart(&self) -> Result<bool, BackendError> {
        Ok(false)
    }
}

/// The sandboxes behind one [`SeparateSandbox`]: one for each session, or one for all.
#[async_trait]
pub trait SandboxPlaces: Send + Sync + Debug {
    /// The sandbox of `session`; `None` is work outside a session. Nothing is started by asking.
    fn place(&self, session: Option<&str>) -> Arc<dyn SandboxBackend>;

    /// Whether every session has a sandbox of its own.
    fn per_session(&self) -> bool;

    /// Whether the folders of a session are folders of this machine that its sandbox gets ([`Self::set_workspace`]).
    fn mounts_workspace(&self) -> bool {
        false
    }

    /// The name inside of a folder of this machine a session asks for, or why it cannot be mounted.
    fn workspace_folder(&self, folder: &str) -> Result<String, String> {
        Err(format!("'{folder}' is not mounted in this sandbox"))
    }

    /// The folders of this machine the sandbox of `session` gets from now on. Without this call the session has none.
    fn set_workspace(&self, _session: &str, _folders: &[String]) {}

    /// The folders and files of this machine the sandbox of `session` has.
    fn mounts(&self, _session: Option<&str>) -> Vec<Mount> {
        Vec::new()
    }

    /// Whether commands may reach a network; `true` where ish cannot tell.
    fn may_reach_network(&self) -> bool {
        true
    }

    /// What confines the commands of `session`, as far as ish knows.
    fn confinement(&self, _session: Option<&str>) -> SandboxState {
        SandboxState::apart(SandboxMode::App, ConfinementBackend::App, Vec::new())
    }

    /// Whether a sandbox of `session` was noted here before.
    fn knows_session(&self, _session: &str) -> bool {
        false
    }

    /// Notes that `session` has a sandbox here, before it is used: a later process then does not take its first use for
    /// the loss of another one.
    fn note_session(&self, _session: &str) {}

    /// What a model should know about the place beyond its working folder: a sentence each.
    fn about(&self, _session: Option<&str>) -> Vec<String> {
        Vec::new()
    }

    /// The session ended for good: its sandbox is removed, when it has one of its own.
    async fn close_session(&self, session: &str) -> Vec<String>;

    /// The session is put aside and may come back: its sandbox may stop, with its files kept.
    async fn rest_session(&self, session: &str);

    /// Removes every sandbox. Returns what could not be removed.
    async fn close(&self) -> Vec<String>;
}

/// A sandbox: a folder of this machine, or a place behind a backend.
#[derive(Clone, Debug)]
pub enum Sandbox {
    Local(Box<LocalSandbox>),
    Separate(SeparateSandbox),
}

impl From<LocalSandbox> for Sandbox {
    fn from(sandbox: LocalSandbox) -> Self {
        Sandbox::Local(Box::new(sandbox))
    }
}

impl From<&LocalSandbox> for Sandbox {
    fn from(sandbox: &LocalSandbox) -> Self {
        sandbox.clone().into()
    }
}

impl From<SeparateSandbox> for Sandbox {
    fn from(sandbox: SeparateSandbox) -> Self {
        Sandbox::Separate(sandbox)
    }
}

impl From<&Sandbox> for Sandbox {
    fn from(sandbox: &Sandbox) -> Self {
        sandbox.clone()
    }
}

impl Sandbox {
    /// The sandbox as a folder of this machine, when it is one.
    pub fn local(&self) -> Option<&LocalSandbox> {
        match self {
            Sandbox::Local(sandbox) => Some(sandbox),
            Sandbox::Separate(_) => None,
        }
    }

    /// [`local`](Self::local) for an operation that works on nothing else; the error names it.
    pub fn local_for(&self, operation: &str) -> Result<&LocalSandbox, String> {
        self.local().ok_or_else(|| {
            format!("{operation} is not available: this sandbox is not a folder of this machine")
        })
    }

    /// The sandbox behind a backend, when it is one.
    pub fn separate(&self) -> Option<&SeparateSandbox> {
        match self {
            Sandbox::Local(_) => None,
            Sandbox::Separate(sandbox) => Some(sandbox),
        }
    }

    /// Whether a command may ask to run outside what confines it now. There is no way out of a sandbox apart.
    pub fn may_ask(&self) -> bool {
        self.local().is_some_and(LocalSandbox::may_ask)
    }

    /// What confines its commands whatever a session says; `None`: what the session says.
    pub fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        match self {
            Sandbox::Local(sandbox) => sandbox.own_confinement(),
            Sandbox::Separate(sandbox) => Some(sandbox.own_confinement()),
        }
    }

    /// This sandbox with relative paths and commands starting in `folder`.
    pub fn with_working_dir(self, folder: &str) -> Result<Self, String> {
        Ok(match self {
            Sandbox::Local(sandbox) => sandbox.with_working_dir(folder)?.into(),
            Sandbox::Separate(sandbox) => sandbox.with_working_dir(folder)?.into(),
        })
    }

    /// Names the tool of the run that reads a stored output.
    pub fn with_output_reader_name(self, reader: impl Into<String>) -> Self {
        match self {
            Sandbox::Local(sandbox) => sandbox.with_output_reader_name(reader).into(),
            Sandbox::Separate(sandbox) => sandbox.with_output_reader_name(reader).into(),
        }
    }

    /// The built-in tools `selection` mounts, bound to this sandbox.
    pub fn coding_tools(&self, selection: &ToolSelection) -> MountedTools {
        match self {
            Sandbox::Local(sandbox) => sandbox.coding_tools(selection),
            Sandbox::Separate(sandbox) => sandbox.coding_tools(selection),
        }
    }

    /// The `read` that opens this sandbox's stored outputs, under `name`.
    pub fn output_reader(&self, name: &str) -> Arc<dyn ToolBackend> {
        match self {
            Sandbox::Local(sandbox) => sandbox.output_reader(name),
            Sandbox::Separate(sandbox) => sandbox.output_reader(name),
        }
    }

    /// The tools a Rust agent builder mounts.
    pub fn agent_tools(&self) -> Vec<Arc<dyn ToolBackend>> {
        self.coding_tools(&crate::sandbox_tools::selection(false))
            .tools
    }

    /// [`agent_tools`](Self::agent_tools) plus the restricted `eval_code` tool.
    pub fn agent_tools_with_eval(&self) -> Vec<Arc<dyn ToolBackend>> {
        self.coding_tools(&crate::sandbox_tools::selection(true))
            .tools
    }
}

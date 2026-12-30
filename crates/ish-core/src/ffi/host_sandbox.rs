//! A sandbox the application supplies: its own functions run the commands and carry the files, ish does everything
//! else ([`crate::caps::backend`]).
//!
//! What a function answers is checked, never believed: too much output is cut, the files of an answer must be the ones
//! asked for, and a function that takes too long fails the call. A late answer goes nowhere.

use super::host_ops::HostCall;
use super::{invalid_argument, next_handle, UniversalHandleRegistry};
use crate::caps::backend::{
    BackendCommand, BackendError, BackendOutput, FileError, SandboxBackend, SandboxPlaces, Upload,
    SANDBOX_UNAVAILABLE,
};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The functions a backend must have.
const REQUIRED: [&str; 3] = ["execute", "upload_files", "download_files"];
/// The function told that a sandbox is not needed any more.
const CLOSE: &str = "close";
/// How long a function may take beyond the time its work was given.
const ANSWER_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(10)
};
/// So many calls that have not returned within the grace after they were given up end the use of the functions, beside
/// those that are under way: each holds a thread.
const MOST_LOST: usize = 8;
/// How long the files of one call may take.
const FILE_WORK: Duration = Duration::from_secs(120);
/// How much output of one command is kept.
const MOST_OUTPUT: usize = 1024 * 1024;
/// How much text of a failed function is told on.
const MOST_ERROR: usize = 2000;

/// The application's functions, released when the last sandbox made with them is gone.
struct HostFunctions {
    host: Arc<dyn HostCall + Send>,
    served: HashSet<String>,
    on_close: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Calls nobody waits for any more that have not returned.
    given_up: Mutex<Vec<Arc<Call>>>,
}

impl Drop for HostFunctions {
    fn drop(&mut self) {
        if let Some(on_close) = self.on_close.lock().take() {
            on_close();
        }
    }
}

/// An open backend: what a `Sandbox` is made with.
#[derive(Clone)]
pub(crate) struct HostPlaces {
    functions: Arc<HostFunctions>,
    pub(super) working_dir: String,
    per_session: bool,
}

impl std::fmt::Debug for HostPlaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPlaces")
            .field("working_dir", &self.working_dir)
            .field("per_session", &self.per_session)
            .finish_non_exhaustive()
    }
}

/// Opens a backend of the functions `options.functions` names and answers its handle.
pub(crate) fn open(
    reg: &UniversalHandleRegistry,
    options: &Value,
    host: Arc<dyn HostCall + Send>,
    on_close: Box<dyn FnOnce() + Send>,
) -> Result<Value, String> {
    let served: HashSet<String> = options
        .get("functions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_string))
        .collect();
    for name in REQUIRED {
        if !served.contains(name) {
            return Err(invalid_argument(format!(
                "a sandbox backend needs the function {name}"
            )));
        }
    }
    if let Some(name) = served
        .iter()
        .find(|name| *name != CLOSE && !REQUIRED.contains(&name.as_str()))
    {
        return Err(invalid_argument(format!(
            "a sandbox backend has no function '{name}'"
        )));
    }
    let per_session = super::separate_sandbox::per_session(options, "backend")?;
    let working_dir = match options.get("working_dir") {
        None | Some(Value::Null) => "/workspace".to_string(),
        Some(value) => {
            let folder = value
                .as_str()
                .ok_or_else(|| invalid_argument("working_dir must be a string"))?;
            crate::caps::backend::absolute_path("working_dir", folder).map_err(invalid_argument)?
        }
    };
    let places = HostPlaces {
        functions: Arc::new(HostFunctions {
            host,
            served,
            on_close: parking_lot::Mutex::new(Some(on_close)),
            given_up: Mutex::default(),
        }),
        working_dir: working_dir.clone(),
        per_session,
    };
    let handle = next_handle("sandbox_backend");
    reg.sandbox_backends.insert(handle.clone(), places);
    Ok(json!({"handle": handle, "working_dir": working_dir}))
}

/// The backend `handle` names.
pub(super) fn backend_of(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Result<HostPlaces, String> {
    reg.sandbox_backends
        .get(handle)
        .map(|places| places.clone())
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid sandbox backend handle"))
}

#[async_trait]
impl SandboxPlaces for HostPlaces {
    fn place(&self, session: Option<&str>) -> Arc<dyn SandboxBackend> {
        Arc::new(HostPlace {
            functions: self.functions.clone(),
            session: session.filter(|_| self.per_session).map(str::to_string),
        })
    }

    fn per_session(&self) -> bool {
        self.per_session
    }

    async fn close_session(&self, session: &str) -> Vec<String> {
        if self.per_session {
            self.tell_closed(Some(session)).await
        } else {
            Vec::new()
        }
    }

    /// Nothing is told: the application decides when a sandbox of its own rests.
    async fn rest_session(&self, _session: &str) {}

    async fn close(&self) -> Vec<String> {
        self.tell_closed(None).await
    }
}

impl HostPlaces {
    /// Tells the application that the sandbox of `session` is not needed any more; what went wrong.
    async fn tell_closed(&self, session: Option<&str>) -> Vec<String> {
        if !self.functions.served.contains(CLOSE) {
            return Vec::new();
        }
        let request = json!({"session_id": session});
        match self.functions.ask(CLOSE, request, FILE_WORK).await {
            Ok(_) => Vec::new(),
            Err(error) => vec![format!("the sandbox was not closed: {error}")],
        }
    }
}

/// Cancels the request when the call that waits for it is given up.
struct Asked {
    functions: Arc<HostFunctions>,
    cancel: CancellationToken,
    call: Arc<Call>,
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.cancel.cancel();
        if !self.call.returned.load(Ordering::SeqCst) {
            let _ = self.call.given_up.set(Instant::now());
            self.functions.given_up.lock().push(self.call.clone());
        }
    }
}

/// One call of a function whose answer is waited for, or was.
#[derive(Default)]
struct Call {
    returned: AtomicBool,
    given_up: OnceLock<Instant>,
}

impl HostFunctions {
    /// Whether so many calls run on, long after they were given up, that the functions are not to be called. A call that
    /// was just cancelled is none of them: it has the grace to return.
    fn stuck(&self) -> bool {
        let mut calls = self.given_up.lock();
        calls.retain(|call| !call.returned.load(Ordering::SeqCst));
        let lost = |call: &&Arc<Call>| {
            let since = call.given_up.get();
            since.is_some_and(|since| since.elapsed() >= ANSWER_GRACE)
        };
        calls.iter().filter(lost).count() >= MOST_LOST
    }

    /// Calls `name` and waits for its answer, `limit` and a grace long.
    async fn ask(
        self: &Arc<Self>,
        name: &'static str,
        request: Value,
        limit: Duration,
    ) -> Result<Value, BackendError> {
        if self.stuck() {
            return Err(BackendError::Unavailable(
                "the sandbox's functions do not return. Nothing was run.".into(),
            ));
        }
        let asked = Asked {
            functions: self.clone(),
            cancel: CancellationToken::new(),
            call: Arc::default(),
        };
        let (functions, cancel, call) = (self.clone(), asked.cancel.clone(), asked.call.clone());
        let answer = tokio::task::spawn_blocking(move || {
            let answer = functions.host.call_cancelable(name, &request, &cancel);
            call.returned.store(true, Ordering::SeqCst);
            answer.map_err(failure)
        });
        match tokio::time::timeout(limit.saturating_add(ANSWER_GRACE), answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => Err(BackendError::Failed(format!("{name} failed: {error}"))),
            Err(_) => Err(BackendError::Late(format!(
                "the function {name} of the sandbox did not answer within {} seconds",
                limit.saturating_add(ANSWER_GRACE).as_secs()
            ))),
        }
    }
}

/// What the failure `text` of an application's function means for the call.
fn failure(text: String) -> BackendError {
    let code = super::host_failure::outcome_of(&text).map(|outcome| outcome.code);
    let message = ish_data_plane::callback_failure::strip_owned(text);
    let mut told: String = message.chars().take(MOST_ERROR).collect();
    if told.len() < message.len() {
        told.push_str(" [cut]");
    }
    match code.as_deref() {
        Some(SANDBOX_UNAVAILABLE) => BackendError::Unavailable(told),
        Some(crate::caps::backend::SANDBOX_GONE) => BackendError::Gone(told),
        Some(crate::caps::backend::STREAM_CANCELLED) => BackendError::Cancelled(told),
        _ => BackendError::Failed(told),
    }
}

/// The application's sandbox of one session, or the one outside sessions.
struct HostPlace {
    functions: Arc<HostFunctions>,
    session: Option<String>,
}

impl std::fmt::Debug for HostPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPlace")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// An answer that is not what `name` has to answer.
fn wrong(name: &str, what: impl std::fmt::Display) -> BackendError {
    BackendError::Failed(format!(
        "the function {name} of the sandbox answered wrongly: {what}"
    ))
}

/// The error a file of an answer names, if any.
fn file_error(file: &Value) -> Option<FileError> {
    let word = file.get("error").and_then(Value::as_str)?;
    let message = file.get("message").and_then(Value::as_str);
    Some(match word {
        "file_not_found" => FileError::NotFound,
        "is_directory" => FileError::IsDirectory,
        "permission_denied" => FileError::PermissionDenied,
        "invalid_path" => FileError::InvalidPath,
        word => FileError::Other(message.unwrap_or(word).chars().take(MOST_ERROR).collect()),
    })
}

fn path_of(file: &Value) -> Option<&str> {
    file.get("path").and_then(Value::as_str)
}

#[async_trait]
impl SandboxBackend for HostPlace {
    async fn execute(&self, command: BackendCommand) -> Result<BackendOutput, BackendError> {
        let request = json!({
            "command": command.command,
            "timeout": command.timeout.as_secs_f64(),
            "session_id": self.session,
        });
        let answer = self
            .functions
            .ask("execute", request, command.timeout)
            .await?;
        let mut output = answer
            .get("output")
            .and_then(Value::as_str)
            .ok_or_else(|| wrong("execute", "output must be a string"))?
            .to_string();
        let exit_code = answer
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok())
            .ok_or_else(|| wrong("execute", "exit_code must be an integer"))?;
        let mut truncated = answer.get("truncated").and_then(Value::as_bool) == Some(true);
        if output.len() > MOST_OUTPUT {
            let end = (0..=MOST_OUTPUT)
                .rev()
                .find(|at| output.is_char_boundary(*at));
            output.truncate(end.unwrap_or(0));
            truncated = true;
        }
        Ok(BackendOutput {
            output,
            exit_code,
            truncated,
        })
    }

    async fn upload_files(
        &self,
        files: Vec<Upload>,
    ) -> Result<Vec<Result<(), FileError>>, BackendError> {
        const NAME: &str = "upload_files";
        let sent: Vec<Value> = files
            .iter()
            .map(|file| json!({"path": file.path, "content": STANDARD.encode(&file.content)}))
            .collect();
        let request = json!({"files": sent, "session_id": self.session});
        let answer = self.functions.ask(NAME, request, FILE_WORK).await?;
        let mut outcomes = vec![Ok(()); files.len()];
        let failed = match &answer {
            Value::Null => &[][..],
            Value::Array(failed) => failed,
            _ => return Err(wrong(NAME, "it must be the list of the files that failed")),
        };
        for file in failed {
            let at = path_of(file)
                .and_then(|path| files.iter().position(|sent| sent.path == path))
                .ok_or_else(|| wrong(NAME, "it names a file that was not sent"))?;
            outcomes[at] = Err(file_error(file).unwrap_or(FileError::Other("failed".into())));
        }
        Ok(outcomes)
    }

    async fn download_files(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
        const NAME: &str = "download_files";
        let request = json!({"paths": paths, "session_id": self.session});
        let answer = self.functions.ask(NAME, request, FILE_WORK).await?;
        let files = answer.as_array().map(Vec::as_slice).unwrap_or_default();
        if files.len() != paths.len()
            || files
                .iter()
                .zip(&paths)
                .any(|(file, path)| path_of(file) != Some(path))
        {
            return Err(wrong(
                NAME,
                "it must be one entry for each path asked for, in the same order",
            ));
        }
        files
            .iter()
            .map(|file| {
                if let Some(error) = file_error(file) {
                    return Ok(Err(error));
                }
                match file.get("content").and_then(Value::as_str) {
                    Some(content) => STANDARD
                        .decode(content)
                        .map(Ok)
                        .map_err(|_| wrong(NAME, "content must be bytes")),
                    None => Ok(Err(FileError::Other("neither content nor error".into()))),
                }
            })
            .collect()
    }
}

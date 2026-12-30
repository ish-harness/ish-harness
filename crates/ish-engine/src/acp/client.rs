//! The client's `fs` and `terminal` capabilities as a [`ClientBackend`]: ish sends the matching
//! ACP requests through the connection and routes the client's answers back by id. It is set on a
//! session only when the client advertised the capability in `initialize`.

use super::link::Link;
use crate::session::{ClientBackend, CommandError};
use async_trait::async_trait;
use ish_data_plane::acp::method;
use ish_data_plane::tool_backend::DelegatedCommandOutcome;
use serde_json::{json, Value};
use std::time::Duration;

/// The most output bytes a client terminal keeps for one command (it drops the beginning past
/// this). The local `bash` keeps all of a command's output in its stored file; a client terminal
/// holds it in the editor's memory, so it is bounded.
pub const OUTPUT_BYTE_LIMIT: u64 = 16 * 1024 * 1024;

/// How long the client has to answer a request that follows a command (`terminal/kill`,
/// `terminal/output`): a client that never answers must not hold the call for ever.
pub const ANSWER_WAIT: Duration = Duration::from_secs(30);

pub struct AcpClientBackend {
    link: Link,
    fs: bool,
    terminal: bool,
    answer_wait: Duration,
}

impl AcpClientBackend {
    /// `fs`: the client advertised both `readTextFile` and `writeTextFile`; `terminal`: it
    /// advertised `terminal`.
    pub fn new(link: Link, fs: bool, terminal: bool) -> Self {
        Self {
            link,
            fs,
            terminal,
            answer_wait: ANSWER_WAIT,
        }
    }

    /// Wait this long, instead of [`ANSWER_WAIT`], for the answers that follow a command.
    pub fn with_answer_wait(mut self, wait: Duration) -> Self {
        self.answer_wait = wait;
        self
    }

    async fn call(&self, name: &str, params: Value) -> Result<Value, String> {
        self.link
            .request(name, params)
            .await
            .map_err(|error| error.message)
    }

    /// [`Self::call`] for a request that follows a command: `Err` when the client has not answered
    /// within the wait.
    async fn call_soon(&self, name: &str, params: Value) -> Result<Value, String> {
        match tokio::time::timeout(self.answer_wait, self.call(name, params)).await {
            Ok(answer) => answer,
            Err(_) => Err(format!(
                "the client did not answer {name} within {} s",
                self.answer_wait.as_secs_f64()
            )),
        }
    }

    /// `terminal/create`, in a task of its own: when the call is dropped while the client is still
    /// creating the terminal (a cancelled turn), the terminal the late answer names is stopped and
    /// released all the same.
    async fn create_terminal(
        &self,
        session_id: &str,
        create: Value,
    ) -> Result<TerminalGuard, String> {
        let (link, session_id) = (self.link.clone(), session_id.to_string());
        let (created, answer) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let terminal = link
                .request(method::TERMINAL_CREATE, create)
                .await
                .map_err(|error| error.message)
                .and_then(|created| {
                    created
                        .get("terminalId")
                        .and_then(Value::as_str)
                        .map(|id| TerminalGuard {
                            link: link.clone(),
                            terminal_id: id.to_string(),
                            target: Some(json!({"sessionId": session_id, "terminalId": id})),
                        })
                        .ok_or_else(|| {
                            "the client's terminal/create answer has no terminalId".to_string()
                        })
                });
            // nobody waits any more: the guard this drops stops and releases the terminal
            let _ = created.send(terminal);
        });
        answer
            .await
            .unwrap_or_else(|_| Err("the terminal was not created".into()))
    }
}

#[async_trait]
impl ClientBackend for AcpClientBackend {
    fn has_fs(&self) -> bool {
        self.fs
    }

    fn has_terminal(&self) -> bool {
        self.terminal
    }

    fn answer_wait(&self) -> Duration {
        self.answer_wait
    }

    async fn read_text_file(
        &self,
        session_id: &str,
        path: &str,
        line: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, String> {
        if !self.fs {
            return Err("the client did not advertise fs/read_text_file".into());
        }
        let mut params = json!({"sessionId": session_id, "path": path});
        if let Some(line) = line {
            params["line"] = json!(line);
        }
        if let Some(limit) = limit {
            params["limit"] = json!(limit);
        }
        let result = self.call(method::FS_READ_TEXT_FILE, params).await?;
        result
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the client's fs/read_text_file answer has no content".to_string())
    }

    async fn write_text_file(
        &self,
        session_id: &str,
        path: &str,
        content: &str,
    ) -> Result<(), String> {
        if !self.fs {
            return Err("the client did not advertise fs/write_text_file".into());
        }
        self.call(
            method::FS_WRITE_TEXT_FILE,
            json!({"sessionId": session_id, "path": path, "content": content}),
        )
        .await
        .map(|_| ())
    }

    /// `terminal/create` (`<shell> -c <command>`, keeping at most [`OUTPUT_BYTE_LIMIT`] bytes),
    /// then the terminal is shown on the call, `terminal/wait_for_exit`, `terminal/output`,
    /// `terminal/release`. A client that cannot create the terminal started nothing
    /// ([`CommandError::NotStarted`]). When `timeout_seconds` pass first the command is stopped
    /// with `terminal/kill` and the output so far comes back with no exit code. A call dropped
    /// before it finished (a cancelled turn, a closed session) still sends `terminal/kill` and
    /// `terminal/release`, also for a terminal the client creates after the drop. A client that
    /// does not answer `terminal/kill` or `terminal/output` within [`ANSWER_WAIT`] does not hold
    /// the call: the terminal is released and the call fails.
    async fn run_command(
        &self,
        session_id: &str,
        shell: &str,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: f64,
        on_terminal: &(dyn for<'t> Fn(&'t str) + Send + Sync),
    ) -> Result<DelegatedCommandOutcome, CommandError> {
        if !self.terminal {
            return Err(CommandError::NotStarted(
                "the client did not advertise terminal".into(),
            ));
        }
        let mut create = json!({
            "sessionId": session_id,
            "command": shell,
            "args": ["-c", command],
            "outputByteLimit": OUTPUT_BYTE_LIMIT,
        });
        if let Some(cwd) = cwd {
            create["cwd"] = json!(cwd);
        }
        let mut guard = self
            .create_terminal(session_id, create)
            .await
            .map_err(CommandError::NotStarted)?;
        let target = guard.target.clone().unwrap_or(Value::Null);
        on_terminal(&guard.terminal_id);

        let wait = self.call(method::TERMINAL_WAIT_FOR_EXIT, target.clone());
        let limit = Duration::try_from_secs_f64(timeout_seconds).unwrap_or(Duration::MAX);
        let exit = tokio::time::timeout(limit, wait).await.ok();
        let timed_out = exit.is_none();
        if timed_out {
            // the output is read once the command is stopped, or the client is past answering
            let _ = self.call_soon(method::TERMINAL_KILL, target.clone()).await;
        }
        let output = self.call_soon(method::TERMINAL_OUTPUT, target).await;
        guard.release();

        let output = output.map_err(CommandError::Failed)?;
        let text = output
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let truncated = output
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (exit_code, signal) = match exit {
            None => (None, None),
            Some(waited) => {
                let waited = waited.map_err(CommandError::Failed)?;
                // the status as `terminal/wait_for_exit` gave it, else as `terminal/output` has it
                let status = |key: &str| {
                    waited
                        .get(key)
                        .filter(|value| !value.is_null())
                        .or_else(|| output.pointer(&format!("/exitStatus/{key}")))
                        .cloned()
                };
                (
                    status("exitCode").and_then(|code| code.as_i64()),
                    status("signal").and_then(|signal| signal.as_str().map(str::to_string)),
                )
            }
        };
        Ok(DelegatedCommandOutcome {
            output: text,
            exit_code,
            signal,
            timed_out_after: timed_out.then_some(timeout_seconds),
            truncated_by_host: truncated,
            took_seconds: 0.0,
        })
    }
}

/// A terminal the client created for a call. The call releases it when it has the command's
/// output; dropped before that (a cancelled turn, a closed session), it stops and releases the
/// terminal. Neither waits for the client's answer.
struct TerminalGuard {
    link: Link,
    terminal_id: String,
    /// `None` once the terminal is released.
    target: Option<Value>,
}

impl TerminalGuard {
    /// `terminal/release` (which also stops a command that is still running).
    fn release(&mut self) {
        if let Some(target) = self.target.take() {
            self.link
                .request_unanswered(method::TERMINAL_RELEASE, target);
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.clone() {
            self.link.request_unanswered(method::TERMINAL_KILL, target);
            self.release();
        }
    }
}

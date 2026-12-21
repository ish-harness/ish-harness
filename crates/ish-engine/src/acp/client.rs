//! The client's `fs` and `terminal` capabilities as a [`ClientBackend`]: ish sends the matching
//! ACP requests through the connection and routes the client's answers back by id. It is set on a
//! session only when the client advertised the capability in `initialize`.

use super::link::Link;
use crate::session::ClientBackend;
use async_trait::async_trait;
use ish_data_plane::acp::method;
use serde_json::{json, Value};
use std::time::Duration;

pub struct AcpClientBackend {
    link: Link,
    fs: bool,
    terminal: bool,
}

impl AcpClientBackend {
    /// `fs`: the client advertised both `readTextFile` and `writeTextFile`; `terminal`: it
    /// advertised `terminal`.
    pub fn new(link: Link, fs: bool, terminal: bool) -> Self {
        Self { link, fs, terminal }
    }

    async fn call(&self, name: &str, params: Value) -> Result<Value, String> {
        self.link
            .request(name, params)
            .await
            .map_err(|error| error.message)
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

    /// `terminal/create` (`sh -c <command>`), `terminal/wait_for_exit`, `terminal/output`, then
    /// `terminal/release`. When `timeout_ms` passes first the command is stopped with
    /// `terminal/kill`, and the output so far comes back with no exit code and a note.
    async fn run_command(
        &self,
        session_id: &str,
        command: &str,
        cwd: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<(String, Option<i64>), String> {
        if !self.terminal {
            return Err("the client did not advertise terminal".into());
        }
        let mut create = json!({
            "sessionId": session_id,
            "command": "sh",
            "args": ["-c", command],
        });
        if let Some(cwd) = cwd {
            create["cwd"] = json!(cwd);
        }
        let created = self.call(method::TERMINAL_CREATE, create).await?;
        let terminal_id = created
            .get("terminalId")
            .and_then(Value::as_str)
            .ok_or_else(|| "the client's terminal/create answer has no terminalId".to_string())?
            .to_string();
        let target = json!({"sessionId": session_id, "terminalId": terminal_id});

        let wait = self.call(method::TERMINAL_WAIT_FOR_EXIT, target.clone());
        let (exit, timed_out) = match timeout_ms {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), wait).await {
                Ok(result) => (Some(result), false),
                Err(_) => (None, true),
            },
            None => (Some(wait.await), false),
        };
        if timed_out {
            let _ = self.call(method::TERMINAL_KILL, target.clone()).await;
        }
        let output = self.call(method::TERMINAL_OUTPUT, target.clone()).await;
        let _ = self.call(method::TERMINAL_RELEASE, target).await;

        let output = output?;
        let mut text = output
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if timed_out {
            text.push_str(&format!(
                "\n[the command was stopped after {} ms]",
                timeout_ms.unwrap_or(0)
            ));
            return Ok((text, None));
        }
        let waited = exit.expect("the wait finished")?;
        let code = waited.get("exitCode").and_then(Value::as_i64).or_else(|| {
            output
                .pointer("/exitStatus/exitCode")
                .and_then(Value::as_i64)
        });
        Ok((text, code))
    }
}

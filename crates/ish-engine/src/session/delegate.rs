//! File and command delegation to the ACP client: when the client advertised `fs` / `terminal`
//! in `initialize`, `read`, `write`, `edit` and `bash` calls go to its `fs/*` and `terminal/*`
//! methods (so the agent sees unsaved editor buffers and runs commands in the editor's terminal);
//! otherwise, and for what the client cannot do (images, `byte_offset` reads), the tool's own local
//! implementation runs.
//!
//! A file call is handed to the client only when the tool's own path rule
//! ([`ToolBackend::delegable_path`]) accepts its path inside the workspace, and the client gets
//! that resolved absolute path. Any other call (a path the rule refuses, a stored full output in
//! ish's own folder, a tool with no rule) runs locally, where the tool applies its whole policy.
//!
//! The client runs on this machine (it launched ish and speaks to it over stdio; ACP tells an agent
//! nothing about the client's platform), so a command runs with the shell the local `bash` tool
//! would use ([`ish_caps::shell::resolve_shell`]); when there is none, or when the client cannot
//! start the command (`terminal/create` fails), the local tool runs it.

use super::{ClientBackend, CommandError, Session};
use ish_caps::hidden_text;
use ish_data_plane::events::kind;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct Delegation {
    pub client: Arc<dyn ClientBackend>,
    pub session_id: String,
    pub cwd: Option<String>,
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff"];
const READ_MAX_LINES: u64 = 2_000;
/// The local `read` tool's byte budget for one call, which holds whatever the client sends back.
const READ_MAX_BYTES: usize = ish_caps::file_tools::READ_MAX_BYTES;

fn arg_str<'a>(arguments: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|n| arguments.get(*n).and_then(Value::as_str))
}

fn arg_u64(arguments: &Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|n| arguments.get(*n).and_then(Value::as_u64))
}

/// The absolute path the tool's own rule gives `path`; `None` when the tool has no rule or the rule
/// refuses the path (the local tool then answers the call).
fn delegable(tool: &dyn ToolBackend, path: &str) -> Option<String> {
    match tool.delegable_path(path)? {
        Ok(path) => Some(path.to_string_lossy().into_owned()),
        Err(_) => None,
    }
}

/// The shell a delegated command runs with: the local `bash` tool's, when it exists.
fn delegated_shell() -> Option<String> {
    let shell = ish_caps::shell::resolve_shell();
    shell
        .is_file()
        .then(|| shell.to_string_lossy().into_owned())
}

/// The path and content of a `write` the client can be given.
fn write_arguments(arguments: &Value) -> Option<(&str, &str)> {
    let path = arg_str(arguments, &["path", "file_path"])?;
    Some((path, arg_str(arguments, &["content", "text"])?))
}

/// The path and replacements of an `edit` the client can be given.
fn edit_arguments(arguments: &Value) -> Option<(&str, Vec<(String, String)>)> {
    let path = arg_str(arguments, &["path", "file_path"])?;
    let replacement = |edit: &Value| {
        let old = arg_str(edit, &["old_string", "old_text", "oldText"])?;
        let new = arg_str(edit, &["new_string", "new_text", "newText"])?;
        Some((old.to_string(), new.to_string()))
    };
    let edits = match arguments.get("edits").and_then(Value::as_array) {
        Some(list) => list.iter().map(replacement).collect::<Option<_>>()?,
        None => vec![replacement(arguments)?],
    };
    Some((path, edits))
}

/// How long a permission request waits for the client's text: it can be asked without a change, so it is not held
/// up as long as a call that needs the answer.
const PREVIEW_READ_WAIT: Duration = Duration::from_secs(5);

/// The answer to a read of the client's text.
pub enum HeldText {
    Text(String),
    /// It answered with an error, as for a file there is none of.
    Failed,
    NoAnswer,
}

impl Delegation {
    /// The path as the client is given it when this `write` or `edit` of `tool` works on the text the client holds;
    /// `None`: it works on the file on disk.
    pub fn held_path(&self, tool: &dyn ToolBackend, arguments: &Value) -> Option<String> {
        let path = match tool.name() {
            "write" => write_arguments(arguments)?.0,
            "edit" => edit_arguments(arguments)?.0,
            _ => return None,
        };
        delegable(tool, path).filter(|_| self.client.has_fs())
    }

    /// What the client says it holds of the file at `path`, for the change a permission request shows.
    pub async fn held_text(&self, path: &str) -> HeldText {
        let read = self
            .client
            .read_text_file(&self.session_id, path, None, None);
        let wait = self.client.answer_wait().min(PREVIEW_READ_WAIT);
        match tokio::time::timeout(wait, read).await {
            Ok(Ok(text)) => HeldText::Text(text),
            Ok(Err(_)) => HeldText::Failed,
            Err(_) => HeldText::NoAnswer,
        }
    }

    /// `None`: not delegated, run the tool itself. `Some(Err(message))`: the client failed; the
    /// message becomes the tool's error result.
    pub async fn run(
        &self,
        tool: &dyn ToolBackend,
        session: &Session,
        arguments: &Value,
    ) -> Option<Result<String, String>> {
        match tool.name() {
            "read" if self.client.has_fs() => self.read(tool, arguments).await,
            "write" if self.client.has_fs() => self.write(tool, arguments).await,
            "edit" if self.client.has_fs() => self.edit(tool, arguments).await,
            "bash" if self.client.has_terminal() => self.bash(tool, session, arguments).await,
            _ => None,
        }
    }

    async fn read(
        &self,
        tool: &dyn ToolBackend,
        arguments: &Value,
    ) -> Option<Result<String, String>> {
        let path = arg_str(arguments, &["path", "file_path"])?;
        if arg_u64(arguments, &["byte_offset", "byteOffset"]).unwrap_or(0) > 0 {
            return None;
        }
        let extension = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            return None;
        }
        let offset = arg_u64(arguments, &["offset"]).unwrap_or(1).max(1);
        let limit = arg_u64(arguments, &["limit"])
            .unwrap_or(READ_MAX_LINES)
            .clamp(1, READ_MAX_LINES);
        let abs = delegable(tool, path)?;
        let text = match self
            .client
            .read_text_file(&self.session_id, &abs, Some(offset), Some(limit + 1))
            .await
        {
            Ok(text) => text,
            Err(error) => return Some(Err(format!("could not read '{path}': {error}"))),
        };
        if text.is_empty() {
            return Some(Ok("(empty file)".to_string()));
        }
        let mut out = String::new();
        let mut budget = READ_MAX_BYTES;
        let mut continue_at = None;
        for (i, line) in text.lines().enumerate() {
            let number = offset + i as u64;
            if i as u64 >= limit {
                continue_at = Some(number);
                break;
            }
            // the local tool's byte budget for one read, whatever the client sent
            if line.len() + 1 > budget {
                if i == 0 {
                    // one line over the whole budget: the local tool reads it in pieces
                    return None;
                }
                continue_at = Some(number);
                break;
            }
            budget -= line.len() + 1;
            out.push_str(&format!("{number}: {line}\n"));
        }
        match continue_at {
            Some(next) => out.push_str(&format!("[continue with offset={next}]")),
            None => out.truncate(out.trim_end_matches('\n').len()),
        }
        Some(Ok(out))
    }

    async fn write(
        &self,
        tool: &dyn ToolBackend,
        arguments: &Value,
    ) -> Option<Result<String, String>> {
        let (path, content) = write_arguments(arguments)?;
        let abs = delegable(tool, path)?;
        if hidden_text::marks(content) > 0 {
            // (A file that is not there cannot be read either.)
            let held = self
                .client
                .read_text_file(&self.session_id, &abs, None, None);
            let held = held.await.map_or(0, |text| hidden_text::marks(&text));
            if let Err(refusal) = hidden_text::refuse_write(path, content, held) {
                return Some(Err(refusal));
            }
        }
        Some(
            self.client
                .write_text_file(&self.session_id, &abs, content)
                .await
                .map(|_| format!("wrote {} bytes to {path}", content.len()))
                .map_err(|error| format!("could not write '{path}': {error}")),
        )
    }

    async fn edit(
        &self,
        tool: &dyn ToolBackend,
        arguments: &Value,
    ) -> Option<Result<String, String>> {
        let (path, edits) = edit_arguments(arguments)?;
        let abs = delegable(tool, path)?;
        let mut text = match self
            .client
            .read_text_file(&self.session_id, &abs, None, None)
            .await
        {
            Ok(text) => text,
            Err(error) => return Some(Err(format!("could not read '{path}': {error}"))),
        };
        let mut failures = Vec::new();
        for (index, (old, new)) in edits.iter().enumerate() {
            let label = if edits.len() == 1 {
                "edit".to_string()
            } else {
                format!("edit {}", index + 1)
            };
            if old.is_empty() {
                failures.push(format!("{label}: old_string is empty."));
                continue;
            }
            if let Err(refusal) = hidden_text::refuse_edit(old, new) {
                failures.push(format!("{label}: {refusal}"));
                continue;
            }
            match text.matches(old.as_str()).count() {
                0 => failures.push(format!(
                    "{label}: old_string not found.{}",
                    hidden_text::why_not_found(old)
                )),
                1 => text = text.replacen(old.as_str(), new, 1),
                n => failures.push(format!(
                    "{label}: old_string matches {n} places; add surrounding lines so it matches one."
                )),
            }
        }
        if !failures.is_empty() {
            return Some(Err(format!(
                "{} of {} edits failed; {path} is unchanged.\n{}",
                failures.len(),
                edits.len(),
                failures.join("\n")
            )));
        }
        Some(
            self.client
                .write_text_file(&self.session_id, &abs, &text)
                .await
                .map(|_| format!("edited {path}: {} edit(s) applied", edits.len()))
                .map_err(|error| format!("could not write '{path}': {error}")),
        )
    }

    async fn bash(
        &self,
        tool: &dyn ToolBackend,
        session: &Session,
        arguments: &Value,
    ) -> Option<Result<String, String>> {
        let command = arg_str(arguments, &["command", "cmd"])?;
        // a call that sends the command to the background is not delegated: the client's terminal
        // is released at the end of the call, so a job would not outlive it
        if arguments
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return None;
        }
        // the tool's own command rule (default timeout, output cap) applies, or the call runs locally
        let requested = arguments.get("timeout").and_then(Value::as_f64);
        let timeout = match tool.delegated_command_timeout(requested)? {
            Ok(seconds) => seconds,
            Err(_) => return None,
        };
        let shell = delegated_shell()?;
        // a folder the call names goes through the tool's own rule, as for a file
        let cwd = match arg_str(arguments, &["cwd", "workdir"]).filter(|c| !c.trim().is_empty()) {
            Some(dir) => Some(delegable(tool, dir)?),
            None => self.cwd.clone(),
        };
        let call_id = crate::subagents::CURRENT_CALL
            .try_with(|scope| scope.call_id.clone())
            .ok();
        let shown = |terminal_id: &str| {
            if let Some(call_id) = &call_id {
                session.show_terminal(call_id, terminal_id);
            }
        };
        let started = std::time::Instant::now();
        let ran = self
            .client
            .run_command(
                &self.session_id,
                &shell,
                command,
                cwd.as_deref(),
                timeout,
                &shown,
            )
            .await;
        let mut outcome = match ran {
            Ok(outcome) => outcome,
            // nothing ran (the client has no such shell, or cannot open a terminal now): the
            // local tool runs the command, and the session says why
            Err(CommandError::NotStarted(reason)) => {
                session.emit(
                    kind::WARNING,
                    json!({"code": "client_terminal_not_started", "message": format!(
                        "the client could not start the command in its terminal ({reason}); \
                         it runs with the local shell"
                    )}),
                );
                return None;
            }
            Err(CommandError::Failed(message)) => return Some(Err(message)),
        };
        outcome.took_seconds = started.elapsed().as_secs_f64();
        // a command stopped at its timeout says so itself; any other one with no exit code did
        // not finish, and the call's end says that
        if outcome.exit_code.is_none() && outcome.timed_out_after.is_none() {
            if let Some(call) = session
                .in_flight
                .lock()
                .iter_mut()
                .find(|call| Some(&call.id) == call_id.as_ref())
            {
                call.signal = outcome.signal.clone();
                call.unfinished = true;
            }
        }
        Some(
            tool.delegated_command_result(&outcome)
                .unwrap_or_else(|| Err("the tool has no command rule".into())),
        )
    }
}

impl Session {
    /// The client's terminal running call `call_id`'s command: recorded on the call (its end
    /// names it too) and announced as a `tool_update`, so the client shows the live terminal.
    fn show_terminal(&self, call_id: &str, terminal_id: &str) {
        let locations = {
            let mut calls = self.in_flight.lock();
            match calls.iter_mut().find(|c| c.id == call_id) {
                Some(call) => {
                    call.terminal_id = Some(terminal_id.to_string());
                    call.locations.clone()
                }
                None => return,
            }
        };
        self.emit(
            kind::TOOL_UPDATE,
            json!({"id": call_id, "status": "in_progress", "locations": locations,
                   "terminal_id": terminal_id}),
        );
    }
}

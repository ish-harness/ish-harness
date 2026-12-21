//! File and command delegation to the ACP client: when the client advertised `fs` / `terminal`
//! in `initialize`, `read`, `write`, `edit` and `bash` calls go to its `fs/*` and `terminal/*`
//! methods (so the agent sees unsaved editor buffers and runs commands in the editor's terminal);
//! otherwise, and for what the client cannot do (images, `byte_offset` reads), the tool's own local
//! implementation runs.

use super::ClientBackend;
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone)]
pub struct Delegation {
    pub client: Arc<dyn ClientBackend>,
    pub session_id: String,
    pub cwd: Option<String>,
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff"];
const READ_MAX_LINES: u64 = 2_000;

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

fn absolute(cwd: Option<&str>, path: &str) -> String {
    let path = std::path::Path::new(path);
    match cwd {
        Some(cwd) if path.is_relative() => std::path::Path::new(cwd)
            .join(path)
            .to_string_lossy()
            .into_owned(),
        _ => path.to_string_lossy().into_owned(),
    }
}

impl Delegation {
    /// `None`: not delegated, run the tool itself. `Some(Err(message))`: the client failed; the
    /// message becomes the tool's error result.
    pub async fn run(&self, tool: &str, arguments: &Value) -> Option<Result<String, String>> {
        match tool {
            "read" if self.client.has_fs() => self.read(arguments).await,
            "write" if self.client.has_fs() => self.write(arguments).await,
            "edit" if self.client.has_fs() => self.edit(arguments).await,
            "bash" if self.client.has_terminal() => self.bash(arguments).await,
            _ => None,
        }
    }

    async fn read(&self, arguments: &Value) -> Option<Result<String, String>> {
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
        let abs = absolute(self.cwd.as_deref(), path);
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
        let mut more = false;
        for (i, line) in text.lines().enumerate() {
            if i as u64 >= limit {
                more = true;
                break;
            }
            out.push_str(&format!("{}: {line}\n", offset + i as u64));
        }
        if more {
            out.push_str(&format!("[continue with offset={}]", offset + limit));
        } else {
            out.truncate(out.trim_end_matches('\n').len());
        }
        Some(Ok(out))
    }

    async fn write(&self, arguments: &Value) -> Option<Result<String, String>> {
        let path = arg_str(arguments, &["path", "file_path"])?;
        let content = arg_str(arguments, &["content", "text"])?;
        let abs = absolute(self.cwd.as_deref(), path);
        Some(
            self.client
                .write_text_file(&self.session_id, &abs, content)
                .await
                .map(|_| format!("wrote {} bytes to {path}", content.len()))
                .map_err(|error| format!("could not write '{path}': {error}")),
        )
    }

    async fn edit(&self, arguments: &Value) -> Option<Result<String, String>> {
        let path = arg_str(arguments, &["path", "file_path"])?;
        let mut edits: Vec<(String, String)> = Vec::new();
        if let Some(list) = arguments.get("edits").and_then(Value::as_array) {
            for edit in list {
                let old = arg_str(edit, &["old_string", "old_text", "oldText"])?.to_string();
                let new = arg_str(edit, &["new_string", "new_text", "newText"])?.to_string();
                edits.push((old, new));
            }
        } else {
            edits.push((
                arg_str(arguments, &["old_string", "old_text", "oldText"])?.to_string(),
                arg_str(arguments, &["new_string", "new_text", "newText"])?.to_string(),
            ));
        }
        let abs = absolute(self.cwd.as_deref(), path);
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
            match text.matches(old.as_str()).count() {
                0 => failures.push(format!("{label}: old_string not found.")),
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

    async fn bash(&self, arguments: &Value) -> Option<Result<String, String>> {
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
        let timeout_ms = arg_u64(arguments, &["timeout_ms"])
            .or_else(|| arg_u64(arguments, &["timeout"]).map(|s| s.saturating_mul(1000)));
        let cwd = arg_str(arguments, &["cwd", "workdir"])
            .map(str::to_string)
            .or_else(|| self.cwd.clone());
        Some(
            match self
                .client
                .run_command(&self.session_id, command, cwd.as_deref(), timeout_ms)
                .await
            {
                Ok((output, Some(code))) if code != 0 => {
                    Ok(format!("{output}\n[exit code {code}]"))
                }
                Ok((output, _)) => Ok(output),
                Err(error) => Err(error),
            },
        )
    }
}

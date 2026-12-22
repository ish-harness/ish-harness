//! The agent's file and shell tools on `LocalSandbox` (B.1–B.4): `bash`, paged `read`, multi-edit
//! `edit`, `write`, and the path policy they share. The 0.2.0 `read_file`, `write_file`,
//! `edit_file` and `execute` methods keep their behaviour and are not touched here.

use crate::os_sandbox::{LocalSandbox, ProcessLimits};
use crate::output_cap::{cap_view, inline_view};
use crate::shell::{
    fallback_git_identity, resolve_shell, shell_environment, ShellCallRequest,
    DEFAULT_BASH_TIMEOUT_SECONDS,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Lines `read` returns per call at most.
pub const READ_MAX_LINES: usize = 2_000;
/// Bytes of file content `read` returns per call at most.
pub const READ_MAX_BYTES: usize = 51_200;
/// Characters of the changed-lines excerpt an `edit` result shows at most (whole result ≤ 800).
pub const EDIT_RESULT_MAX_CHARS: usize = 800;

/// One replacement of an `edit` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditSpec {
    pub old_string: String,
    pub new_string: String,
}

/// What a built-in tool result left on disk: the file holding the uncapped output, so the loop
/// reads it from here instead of parsing the "full output: <path>" marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutputRecord {
    /// The tool that produced the result (`bash`, `grep`, `glob`, `ls`).
    pub tool: String,
    /// The file holding every byte of the raw output (never changed after the call returned).
    pub raw_output_path: PathBuf,
    /// Size of that file in bytes.
    pub raw_bytes: u64,
    /// The result text is a cut of the output (head, marker, tail).
    pub truncated: bool,
    /// Characters of the inline view the cut left out (0 when not truncated).
    pub omitted_chars: usize,
    /// Warnings the call raised, as (code, message).
    pub warnings: Vec<(String, String)>,
}

impl ToolOutputRecord {
    /// The uncapped output, decoded as the inline view (UTF-8, `\r` handling) is not applied: the
    /// raw bytes with invalid UTF-8 replaced.
    pub fn full_output(&self) -> std::io::Result<String> {
        Ok(String::from_utf8_lossy(&std::fs::read(&self.raw_output_path)?).into_owned())
    }
}

impl LocalSandbox {
    /// The absolute path a file tool call names. A path outside the workspace (absolute, through
    /// a symlink, or with `..`) is refused unless the sandbox is `isolated` (B.0).
    pub fn tool_path(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("path must not be empty".into());
        }
        if self.isolated {
            Ok(self.resolve_unchecked(path))
        } else {
            self.resolve(path)
        }
    }

    /// Whether `path` (absolute) lies inside the workspace.
    fn inside_workspace(&self, path: &Path) -> bool {
        ish_data_plane::paths::strip_canonical_prefix(path, &self.root_dir).is_some()
    }

    /// The folder holding full tool outputs, created on first use.
    pub fn output_folder(&self) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.output_dir)
            .map_err(|e| format!("could not create the output folder: {e}"))?;
        Ok(ish_data_plane::paths::canonicalize(&self.output_dir)
            .unwrap_or_else(|_| self.output_dir.clone()))
    }

    /// `read` limited to the output folder, read-only: what an agent with neither `bash` nor
    /// `read` gets so a stored full output stays reachable (Rules: nothing is discarded).
    pub fn read_output_file(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<String, String> {
        let folder = self.output_folder()?;
        let candidate = PathBuf::from(path);
        let resolved = ish_data_plane::paths::canonicalize(&candidate)
            .map_err(|_| format!("'{path}' is not a stored output file."))?;
        if ish_data_plane::paths::strip_canonical_prefix(&resolved, &folder).is_none() {
            return Err(format!(
                "Access denied: only files in the output folder '{}' can be read here.",
                folder.display()
            ));
        }
        read_paged(&resolved, path, offset, limit, byte_offset)
    }

    /// Write `text` as the full output of a tool result and return the inline form: the output
    /// itself up to 12,000 characters, else the head, the omission marker and the tail.
    pub fn store_and_cap(
        &self,
        tool: &str,
        raw: &[u8],
    ) -> Result<(String, Option<ToolOutputRecord>), String> {
        let view = inline_view(raw);
        if view.chars().count() <= crate::output_cap::OUTPUT_INLINE_LIMIT {
            return Ok((view, None));
        }
        let folder = self.output_folder()?;
        let path = folder.join(format!("{tool}-{}.out", short_id()));
        std::fs::write(&path, raw).map_err(|e| format!("could not store the full output: {e}"))?;
        let capped = cap_view(&view, &path);
        let record = ToolOutputRecord {
            tool: tool.to_string(),
            raw_output_path: path,
            raw_bytes: raw.len() as u64,
            truncated: true,
            omitted_chars: view.chars().count()
                - crate::output_cap::OUTPUT_HEAD_CHARS
                - crate::output_cap::OUTPUT_TAIL_CHARS,
            warnings: Vec::new(),
        };
        Ok((capped, Some(record)))
    }

    /// `read`: lines numbered from 1, at most 2,000 lines or 51,200 bytes per call, cut only at a
    /// UTF-8 character boundary; ends with "continue with offset=N [byte_offset=B]" when more
    /// remains. `byte_offset` starts inside line `offset`.
    pub fn tool_read(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
        byte_offset: usize,
    ) -> Result<String, String> {
        let resolved = self.tool_path(path)?;
        read_paged(&resolved, path, offset, limit, byte_offset)
    }

    /// An image file (format read from its bytes) as the text part naming path and size plus the
    /// media type and base64 data; `Ok(None)` when the file is not an image. A corrupt image is
    /// an error. Conversion and scaling to the provider's limits happen when the request is built.
    pub fn tool_read_image(&self, path: &str) -> Result<Option<(String, String, String)>, String> {
        use base64::Engine as _;
        let resolved = self.tool_path(path)?;
        if !resolved.is_file() {
            return Ok(None);
        }
        let mut head = [0u8; 32];
        let n = std::fs::File::open(&resolved)
            .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
            .map_err(|e| format!("could not read '{path}': {e}"))?;
        let mime = match image::guess_format(&head[..n]) {
            Ok(image::ImageFormat::Png) => "image/png",
            Ok(image::ImageFormat::Jpeg) => "image/jpeg",
            Ok(image::ImageFormat::Gif) => "image/gif",
            Ok(image::ImageFormat::WebP) => "image/webp",
            _ => return Ok(None),
        };
        let bytes =
            std::fs::read(&resolved).map_err(|e| format!("could not read '{path}': {e}"))?;
        let decoded = image::load_from_memory(&bytes)
            .map_err(|e| format!("image could not be decoded: {e}"))?;
        let text = format!(
            "{path}: {mime} image, {}x{} px, {} bytes",
            decoded.width(),
            decoded.height(),
            bytes.len()
        );
        Ok(Some((
            text,
            mime.to_string(),
            base64::engine::general_purpose::STANDARD.encode(&bytes),
        )))
    }

    /// `write`: create or replace a file, creating parent folders.
    pub fn tool_write(&self, path: &str, content: &str) -> Result<String, String> {
        let resolved = self.tool_path(path)?;
        if resolved.is_dir() {
            return Err(format!("'{path}' is a directory."));
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create folders for '{path}': {e}"))?;
        }
        std::fs::write(&resolved, content).map_err(|e| format!("could not write '{path}': {e}"))?;
        Ok(format!(
            "Wrote {} bytes ({} lines) to {path}.",
            content.len(),
            content.lines().count()
        ))
    }

    /// `edit`: all `edits` apply or none does. Each `old_string` is matched exactly; only when it
    /// has no exact match, a whitespace-tolerant line match that fits exactly one place is used.
    /// Edits apply in order, each to the text the previous ones left.
    pub fn tool_edit(&self, path: &str, edits: &[EditSpec]) -> Result<String, String> {
        let resolved = self.tool_path(path)?;
        if edits.is_empty() {
            return Err("edits must hold at least one {old_string, new_string}".into());
        }
        let bytes =
            std::fs::read(&resolved).map_err(|e| format!("could not read '{path}': {e}"))?;
        let original = String::from_utf8(bytes)
            .map_err(|_| format!("'{path}' is not valid UTF-8; edit works on text files."))?;
        let mut text = original.clone();
        let mut failures = Vec::new();
        let mut shown = Vec::new();
        for (index, edit) in edits.iter().enumerate() {
            let label = if edits.len() == 1 {
                "edit".to_string()
            } else {
                format!("edit {}", index + 1)
            };
            if edit.old_string.is_empty() {
                failures.push(format!("{label}: old_string is empty."));
                continue;
            }
            match locate(&text, &edit.old_string) {
                Located::One(start, end) => {
                    let mut new_text = String::with_capacity(text.len());
                    new_text.push_str(&text[..start]);
                    new_text.push_str(&edit.new_string);
                    new_text.push_str(&text[end..]);
                    shown.push(changed_lines(&new_text, start, edit.new_string.len()));
                    text = new_text;
                }
                Located::Many(count) => failures.push(format!(
                    "{label}: old_string matches {count} places; add surrounding lines so it matches one."
                )),
                Located::None => failures.push(format!(
                    "{label}: old_string not found. Closest lines:\n{}",
                    closest_lines(&text, &edit.old_string)
                )),
            }
        }
        if !failures.is_empty() {
            return Err(format!(
                "{} of {} edits failed; {path} is unchanged.\n{}",
                failures.len(),
                edits.len(),
                failures.join("\n")
            ));
        }
        std::fs::write(&resolved, &text).map_err(|e| format!("could not write '{path}': {e}"))?;
        Ok(edit_summary(path, edits.len(), &shown))
    }

    /// The paths a tool call touches, for per-path ordering (A.6): the engine runs calls on one
    /// path one after another. `None` for tools that touch no single file.
    pub fn touched_path(&self, tool: &str, arguments: &serde_json::Value) -> Option<PathBuf> {
        if !matches!(tool, "read" | "edit" | "write" | "delete") {
            return None;
        }
        let path = crate::coding_tools::argument_path(arguments)?;
        Some(self.resolve_unchecked(&path))
    }

    /// `bash`: run `command` through the sandbox's shell launcher and return the result text.
    pub async fn tool_bash(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<String, String> {
        self.tool_bash_output(command, timeout, cwd)
            .await
            .map(|(text, _)| text)
    }

    /// [`tool_bash`](Self::tool_bash) with the record of the call's full-output file.
    pub async fn tool_bash_output(
        &self,
        command: &str,
        timeout: Option<f64>,
        cwd: Option<&str>,
    ) -> Result<(String, ToolOutputRecord), String> {
        if command.trim().is_empty() {
            return Err("command must not be empty".into());
        }
        let timeout_seconds = timeout
            .or(self.command_defaults.default_timeout)
            .unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
        if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
            return Err("timeout must be a positive number of seconds".into());
        }
        let cwd_path = match cwd.filter(|c| !c.trim().is_empty()) {
            Some(dir) => {
                let resolved = self.tool_path(dir)?;
                if !resolved.is_dir() {
                    return Err(format!("cwd '{dir}' is not a directory."));
                }
                resolved
            }
            None => self.root_dir.clone(),
        };
        let host: BTreeMap<String, String> = std::env::vars().collect();
        let mut env = shell_environment(&host, self.isolated, &self.secret_env_vars);
        for (key, value) in fallback_git_identity(&env, &cwd_path) {
            env.insert(key, value);
        }
        let call_id = short_id();
        let folder = self.output_folder()?;
        let output_path = folder.join(format!("bash-{call_id}.out"));
        let background_log_path = folder.join("jobs").join(format!("bash-{call_id}.log"));
        let request = ShellCallRequest {
            call_id,
            shell: resolve_shell(),
            command: command.to_string(),
            cwd: cwd_path,
            env: env.into_iter().collect(),
            timeout: Duration::try_from_secs_f64(timeout_seconds)
                .map_err(|e| format!("invalid timeout: {e}"))?,
            limits: self.command_defaults.limits(),
            output_path: output_path.clone(),
            background_log_path,
        };
        let started = Instant::now();
        let outcome = self.launcher().run(request).await?;
        let took = started.elapsed().as_secs_f64();
        *self.last_output_path.lock() = Some(output_path.clone());

        let raw = std::fs::read(&output_path).unwrap_or_default();
        let view = inline_view(&raw);
        let chars = view.chars().count();
        let mut result = cap_view(&view, &output_path);
        let mut notes = Vec::new();
        if outcome.timed_out {
            notes.push(format!(
                "[timed out after {} s; stopped the call's process group — the output above is what it printed so far]",
                format_seconds(timeout_seconds)
            ));
            let job_list = |jobs: &[crate::shell::ShellJob]| {
                jobs.iter()
                    .map(|j| format!("{} (pid {}): {}", j.job_id, j.pid, j.command))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            if !outcome.stopped_jobs.is_empty() {
                notes.push(format!("[stopped: {}]", job_list(&outcome.stopped_jobs)));
            }
            if !outcome.running_jobs.is_empty() {
                notes.push(format!(
                    "[still running: {}]",
                    job_list(&outcome.running_jobs)
                ));
            }
        } else if let Some(code) = outcome.exit_code.filter(|code| *code != 0) {
            notes.push(format!("[exit code {code}]"));
        }
        if took >= 30.0 {
            notes.push(format!("[took {} s]", took.round() as u64));
        }
        if !notes.is_empty() {
            if !result.is_empty() && !result.ends_with('\n') {
                result.push('\n');
            }
            result.push_str(&notes.join("\n"));
        }
        let record = ToolOutputRecord {
            tool: "bash".into(),
            raw_output_path: output_path,
            raw_bytes: raw.len() as u64,
            truncated: chars > crate::output_cap::OUTPUT_INLINE_LIMIT,
            omitted_chars: chars.saturating_sub(
                crate::output_cap::OUTPUT_HEAD_CHARS + crate::output_cap::OUTPUT_TAIL_CHARS,
            ) * usize::from(chars > crate::output_cap::OUTPUT_INLINE_LIMIT),
            warnings: outcome.warnings,
        };
        Ok((result, record))
    }

    /// Limits used by `bash` when the sandbox sets none.
    pub fn bash_limits(&self) -> ProcessLimits {
        self.command_defaults.limits()
    }

    /// Search tools over a folder that may lie outside the workspace (isolated only): a sandbox
    /// rooted there answers; its results are prefixed with the folder.
    pub(crate) fn search_root(
        &self,
        path: &str,
    ) -> Result<(LocalSandbox, String, Option<PathBuf>), String> {
        let resolved = self.tool_path(if path.trim().is_empty() { "." } else { path })?;
        if self.inside_workspace(&resolved) {
            let relative = ish_data_plane::paths::strip_canonical_prefix(&resolved, &self.root_dir)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let relative = if relative.is_empty() {
                ".".to_string()
            } else {
                relative
            };
            return Ok((self.clone(), relative, None));
        }
        let (dir, name) = if resolved.is_dir() {
            (resolved.clone(), ".".to_string())
        } else {
            let parent = resolved
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| format!("'{path}' has no parent folder."))?;
            let name = resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (parent, name)
        };
        let mut scoped = self.clone();
        scoped.root_dir = ish_data_plane::paths::canonicalize(&dir).unwrap_or(dir.clone());
        Ok((scoped, name, Some(dir)))
    }
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

fn format_seconds(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as u64)
    } else {
        format!("{value}")
    }
}

enum Located {
    One(usize, usize),
    Many(usize),
    None,
}

/// Where `needle` lies in `text`: an exact match, or when there is none, a line match that
/// ignores leading/trailing whitespace of every line, accepted only when it fits one place.
fn locate(text: &str, needle: &str) -> Located {
    let count = text.matches(needle).count();
    match count {
        1 => {
            let start = text.find(needle).unwrap_or(0);
            return Located::One(start, start + needle.len());
        }
        0 => {}
        n => return Located::Many(n),
    }
    let text_lines: Vec<&str> = text.split_inclusive('\n').collect();
    let needle_lines: Vec<&str> = needle
        .trim_matches('\n')
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let wanted: Vec<&str> = needle_lines.iter().map(|l| l.trim()).collect();
    if wanted.iter().all(|l| l.is_empty()) || text_lines.len() < wanted.len() {
        return Located::None;
    }
    let mut hits = Vec::new();
    for i in 0..=(text_lines.len() - wanted.len()) {
        if text_lines[i..i + wanted.len()]
            .iter()
            .zip(&wanted)
            .all(|(line, want)| line.trim() == *want)
        {
            hits.push(i);
        }
    }
    match hits.len() {
        0 => Located::None,
        1 => {
            let i = hits[0];
            let start: usize = text_lines[..i].iter().map(|l| l.len()).sum();
            let mut end = start
                + text_lines[i..i + wanted.len()]
                    .iter()
                    .map(|l| l.len())
                    .sum::<usize>();
            // The matched lines end with their newline; the replacement keeps the file's shape
            // when the needle itself did not end with one.
            if !needle.ends_with('\n') && text[..end].ends_with('\n') {
                end -= 1;
                if text[..end].ends_with('\r') {
                    end -= 1;
                }
            }
            Located::One(start, end)
        }
        n => Located::Many(n),
    }
}

/// The three file lines most like the first non-empty line of `needle`, with line numbers.
fn closest_lines(text: &str, needle: &str) -> String {
    let probe = needle
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut scored: Vec<(f64, usize, &str)> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(i, line)| (similarity(probe, line.trim()), i + 1, line))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let lines: Vec<String> = scored
        .into_iter()
        .take(3)
        .filter(|(score, _, _)| *score > 0.0)
        .map(|(_, number, line)| {
            let shown: String = line.chars().take(200).collect();
            format!("{number}: {shown}")
        })
        .collect();
    if lines.is_empty() {
        "(no similar lines)".to_string()
    } else {
        lines.join("\n")
    }
}

/// Dice coefficient over character bigrams.
fn similarity(a: &str, b: &str) -> f64 {
    let bigrams = |s: &str| -> Vec<(char, char)> {
        let chars: Vec<char> = s.to_lowercase().chars().collect();
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (x, y) = (bigrams(a), bigrams(b));
    if x.is_empty() || y.is_empty() {
        return if a.eq_ignore_ascii_case(b) { 1.0 } else { 0.0 };
    }
    let mut used = vec![false; y.len()];
    let mut shared = 0usize;
    for g in &x {
        if let Some(pos) = (0..y.len()).find(|&j| !used[j] && y[j] == *g) {
            used[pos] = true;
            shared += 1;
        }
    }
    2.0 * shared as f64 / (x.len() + y.len()) as f64
}

/// The whole lines of `text` that hold the `len` bytes inserted at `start`, with their numbers;
/// `(number, "")` when the edit removed text.
fn changed_lines(text: &str, start: usize, len: usize) -> (usize, String) {
    let first_line = text[..start].matches('\n').count() + 1;
    if len == 0 {
        return (first_line, String::new());
    }
    let line_start = text[..start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut end = (start + len).min(text.len());
    if end > start && text[..end].ends_with('\n') {
        end -= 1;
    }
    let line_end = text[end..]
        .find('\n')
        .map(|i| end + i)
        .unwrap_or(text.len());
    (first_line, text[line_start..line_end].to_string())
}

/// "Edited PATH (N edits)." plus the changed lines, the whole at most 800 characters.
fn edit_summary(path: &str, count: usize, shown: &[(usize, String)]) -> String {
    let head = if count == 1 {
        format!("Edited {path}.")
    } else {
        format!("Edited {path} ({count} edits).")
    };
    let mut body = String::new();
    for (first_line, new_text) in shown {
        if new_text.is_empty() {
            body.push_str(&format!("{first_line}: (removed)\n"));
            continue;
        }
        for (i, line) in new_text.trim_end_matches('\n').split('\n').enumerate() {
            body.push_str(&format!("{}: {}\n", first_line + i, line));
        }
    }
    let budget =
        EDIT_RESULT_MAX_CHARS.saturating_sub(head.chars().count() + "\nChanged lines:\n".len() + 2);
    let mut excerpt: String = body.trim_end().chars().take(budget).collect();
    if body.trim_end().chars().count() > budget {
        excerpt.pop();
        excerpt.push('…');
    }
    if excerpt.is_empty() {
        head
    } else {
        format!("{head}\nChanged lines:\n{excerpt}")
    }
}

/// The paged read shared by `read` and the output-folder `read`.
fn read_paged(
    resolved: &Path,
    shown_path: &str,
    offset: usize,
    limit: usize,
    byte_offset: usize,
) -> Result<String, String> {
    if resolved.is_dir() {
        return Err(format!("'{shown_path}' is a directory; use ls or glob."));
    }
    let data = std::fs::read(resolved).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("'{shown_path}' not found.")
        } else {
            format!("could not read '{shown_path}': {e}")
        }
    })?;
    let offset = offset.max(1);
    let limit = limit.clamp(1, READ_MAX_LINES);
    if data.is_empty() {
        return Ok("(empty file)".to_string());
    }
    // Line starts; a trailing newline does not open another line.
    let mut starts = vec![0usize];
    for (i, b) in data.iter().enumerate() {
        if *b == b'\n' && i + 1 < data.len() {
            starts.push(i + 1);
        }
    }
    let line_end = |index: usize| -> usize {
        // End of line content (before its newline).
        let next = starts.get(index + 1).copied().unwrap_or(data.len());
        if next > 0 && data.get(next - 1) == Some(&b'\n') {
            next - 1
        } else {
            next
        }
    };
    if offset > starts.len() {
        return Err(format!(
            "offset {offset} is past the end of '{shown_path}' ({} lines).",
            starts.len()
        ));
    }
    let is_boundary = |pos: usize| pos >= data.len() || (data[pos] & 0xC0) != 0x80;

    let mut out = String::new();
    let mut budget = READ_MAX_BYTES;
    let mut emitted = 0usize;
    let mut index = offset - 1;
    let mut continue_at: Option<(usize, usize)> = None; // (line number, byte offset)
    let mut first = true;
    while index < starts.len() {
        if emitted >= limit {
            continue_at = Some((index + 1, 0));
            break;
        }
        let line_start = starts[index];
        let end = line_end(index);
        let mut from = line_start;
        if first && byte_offset > 0 {
            from = (line_start + byte_offset).min(end);
            while from < end && !is_boundary(from) {
                from += 1;
            }
        }
        first = false;
        let has_newline = end < data.len() && data[end] == b'\n';
        let cost = (end - from) + usize::from(has_newline);
        if cost <= budget {
            out.push_str(&format!(
                "{}: {}\n",
                index + 1,
                String::from_utf8_lossy(&data[from..end])
            ));
            budget -= cost;
            emitted += 1;
            index += 1;
            continue;
        }
        if emitted > 0 {
            continue_at = Some((index + 1, 0));
            break;
        }
        // A single line longer than the cap: return a piece, cut at a character boundary.
        let mut cut = from + budget.min(end - from);
        while cut > from && !is_boundary(cut) {
            cut -= 1;
        }
        out.push_str(&format!(
            "{}: {}\n",
            index + 1,
            String::from_utf8_lossy(&data[from..cut])
        ));
        continue_at = Some((index + 1, cut - line_start));
        break;
    }
    match continue_at {
        Some((line, 0)) => out.push_str(&format!("[continue with offset={line}]")),
        Some((line, byte)) => {
            out.push_str(&format!("[continue with offset={line} byte_offset={byte}]"))
        }
        None => {
            out.truncate(out.trim_end_matches('\n').len());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(dir: &tempfile::TempDir) -> LocalSandbox {
        LocalSandbox::new(dir.path().to_str().unwrap())
            .with_output_dir(dir.path().join("..").join(format!("out-{}", short_id())))
    }

    /// Reads a whole file back through successive paged reads.
    fn read_all(sb: &LocalSandbox, path: &str) -> Vec<u8> {
        let mut rebuilt = Vec::new();
        let (mut offset, mut byte) = (1usize, 0usize);
        loop {
            let page = sb.tool_read(path, offset, 2_000, byte).unwrap();
            let (body, next) = match page.rfind("[continue with offset=") {
                Some(i) => (&page[..i], Some(&page[i..])),
                None => (page.as_str(), None),
            };
            // Strip the "N: " prefix of every line; a line piece continues the previous line.
            let piece = next.is_some_and(|note| note.contains("byte_offset="));
            let body = if piece {
                body.strip_suffix('\n').unwrap()
            } else {
                body
            };
            for line in body.split_inclusive('\n') {
                let (_, text) = line.split_once(": ").unwrap();
                rebuilt.extend_from_slice(text.as_bytes());
            }
            match next {
                None => break,
                Some(note) => {
                    let note = note.trim_end_matches(']');
                    offset = note
                        .split("offset=")
                        .nth(1)
                        .unwrap()
                        .split(' ')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    byte = note
                        .split("byte_offset=")
                        .nth(1)
                        .map(|b| b.parse().unwrap())
                        .unwrap_or(0);
                }
            }
        }
        rebuilt
    }

    #[test]
    fn read_returns_exactly_the_byte_cap_whole_and_pages_one_more() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let mut body = String::new();
        while body.len() < READ_MAX_BYTES {
            body.push_str(
                "0123456789abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n",
            );
        }
        body.truncate(READ_MAX_BYTES - 1);
        body.push('\n');
        assert_eq!(body.len(), READ_MAX_BYTES);
        std::fs::write(dir.path().join("a.txt"), &body).unwrap();
        let whole = sb.tool_read("a.txt", 1, 2_000, 0).unwrap();
        assert!(
            !whole.contains("continue with offset"),
            "{}",
            &whole[whole.len() - 80..]
        );
        std::fs::write(dir.path().join("b.txt"), format!("{body}x")).unwrap();
        let paged = sb.tool_read("b.txt", 1, 2_000, 0).unwrap();
        assert!(paged.contains("continue with offset="));
    }

    #[test]
    fn a_five_megabyte_line_is_rebuilt_without_splitting_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let unit = "aé€𝄞z";
        let text = unit.repeat(5 * 1024 * 1024 / unit.len());
        std::fs::write(dir.path().join("big.txt"), &text).unwrap();
        let rebuilt = read_all(&sb, "big.txt");
        assert_eq!(rebuilt, text.as_bytes());
        // Every page is valid UTF-8 by construction (rebuilt via from_utf8_lossy would differ).
        assert!(String::from_utf8(rebuilt).is_ok());
    }

    #[test]
    fn read_pages_lines_and_reports_the_next_offset() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let text: String = (1..=2_500).map(|n| format!("line{n}\n")).collect();
        std::fs::write(dir.path().join("l.txt"), &text).unwrap();
        let page = sb.tool_read("l.txt", 1, 2_000, 0).unwrap();
        assert!(page.starts_with("1: line1\n"));
        assert!(page.ends_with("[continue with offset=2001]"));
        let rest = sb.tool_read("l.txt", 2_001, 2_000, 0).unwrap();
        assert!(rest.ends_with("2500: line2500"));
        assert!(!rest.contains("continue"));
    }

    #[test]
    fn edit_applies_several_edits_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let file = dir.path().join("f.rs");
        std::fs::write(&file, "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
        let ok = sb
            .tool_edit(
                "f.rs",
                &[
                    EditSpec {
                        old_string: "fn a()".into(),
                        new_string: "fn alpha()".into(),
                    },
                    EditSpec {
                        old_string: "fn c()".into(),
                        new_string: "fn gamma()".into(),
                    },
                ],
            )
            .unwrap();
        assert!(ok.chars().count() <= 800);
        assert!(
            ok.contains("1: fn alpha()") && ok.contains("3: fn gamma()"),
            "{ok}"
        );
        let err = sb
            .tool_edit(
                "f.rs",
                &[
                    EditSpec {
                        old_string: "fn b()".into(),
                        new_string: "fn beta()".into(),
                    },
                    EditSpec {
                        old_string: "fn zzz()".into(),
                        new_string: "x".into(),
                    },
                    EditSpec {
                        old_string: "fn".into(),
                        new_string: "x".into(),
                    },
                ],
            )
            .unwrap_err();
        assert!(
            err.contains("edit 2") && err.contains("edit 3") && err.contains("unchanged"),
            "{err}"
        );
        assert!(err.contains("Closest lines"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn alpha() {}\nfn b() {}\nfn gamma() {}\n"
        );
    }

    #[test]
    fn whitespace_tolerant_edit_needs_exactly_one_place() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        let file = dir.path().join("w.py");
        std::fs::write(&file, "def f():\n    x = 1\n    return x\n").unwrap();
        sb.tool_edit(
            "w.py",
            &[EditSpec {
                old_string: "  x = 1\n  return x".into(),
                new_string: "    return 2".into(),
            }],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "def f():\n    return 2\n"
        );
        std::fs::write(&file, "  a = 1\n\n    a = 1\n").unwrap();
        let err = sb
            .tool_edit(
                "w.py",
                &[EditSpec {
                    old_string: "a = 1".into(),
                    new_string: "b".into(),
                }],
            )
            .unwrap_err();
        assert!(err.contains("matches 2 places"), "{err}");
    }

    #[test]
    fn a_long_edit_result_stays_within_800_characters() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(&dir);
        std::fs::write(dir.path().join("e.txt"), "start\nend\n").unwrap();
        let big = "y".repeat(5_000);
        let out = sb
            .tool_edit(
                "e.txt",
                &[EditSpec {
                    old_string: "start".into(),
                    new_string: big,
                }],
            )
            .unwrap();
        assert!(out.chars().count() <= 800, "{}", out.chars().count());
    }

    #[test]
    fn paths_outside_the_workspace_depend_on_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("s.txt"), "secret\n").unwrap();
        let target = outside.path().join("s.txt").to_string_lossy().into_owned();
        let sb = sandbox(&dir);
        assert!(sb
            .tool_read(&target, 1, 10, 0)
            .unwrap_err()
            .contains("Access denied"));
        assert!(sb.tool_read("../s.txt", 1, 10, 0).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
            assert!(sb.tool_read("link/s.txt", 1, 10, 0).is_err());
            assert!(sb.tool_write("link/new.txt", "x").is_err());
        }
        assert!(sb.tool_write(&target, "x").is_err());
        let iso = sandbox(&dir).with_isolated(true);
        assert_eq!(iso.tool_read(&target, 1, 10, 0).unwrap(), "1: secret");
        iso.tool_write(&target, "changed\n").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed\n");
    }
}

//! `glob` and `grep` of a separate sandbox. Files are listed by `find` there and matched here, so a pattern means the
//! same on every sandbox. File contents travel in batches, each one file of its own.

use super::path::absolute;
use super::script::{quote, STATE_DIR};
use super::separate::{SeparateError, SeparateSandbox};
use super::SandboxBackend;
use crate::os_sandbox::{
    read_capped_line, GlobPattern, GrepLimits, GrepSkipped, GREP_LINE_MAX_BYTES,
};
use std::time::Instant;

type Result<T, E = SeparateError> = std::result::Result<T, E>;

/// The longest file list a search takes from the sandbox.
const LIST_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The files of one batch: this many, and about this much content and command text.
const BATCH_FILES: usize = 500;
const BATCH_BYTES: u64 = 16 * 1024 * 1024;
const BATCH_TEXT: usize = 48 * 1024;

/// Each result line with the folder a search outside the working folder ran in.
fn prefixed(text: String, folder: Option<&str>) -> String {
    let Some(folder) = folder else {
        return text;
    };
    if text.starts_with('(') || text.starts_with("Error") {
        return text;
    }
    let folder = folder.trim_end_matches('/');
    text.lines()
        .map(|line| format!("{folder}/{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `name` in the folder `folder`, itself relative to where the search runs.
fn joined(folder: &str, name: &str) -> String {
    if folder == "." {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

/// Whether `path` is where ish keeps its own files, seen from a search that did not start there.
fn own(root: &str, relative: &str, path: &str) -> bool {
    let at = |path: &str| absolute(root, path).unwrap_or_default();
    let inside = |path: &str| super::path::within(STATE_DIR, &at(path));
    inside(path) && !inside(relative)
}

/// A file a search reads: its path from where the search runs, and its size.
struct Found {
    path: String,
    size: u64,
}

impl SeparateSandbox {
    /// The `glob` tool.
    pub async fn tool_glob(&self, pattern: &str, path: &str) -> Result<String> {
        let place = self.place();
        let (root, relative, outside) = self.search_root(place.as_ref(), path).await?;
        let found = self
            .glob_in(place.as_ref(), pattern, &root, &relative, path)
            .await?;
        Ok(prefixed(found, outside.as_deref()))
    }

    /// `Sandbox.glob`: paths relative to the working folder.
    pub async fn glob(&self, pattern: &str, path: &str) -> Result<String> {
        self.tool_glob(pattern, path).await
    }

    /// `Sandbox.grep`.
    pub async fn grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String> {
        self.tool_grep(query, path, case_sensitive).await
    }

    async fn glob_in(
        &self,
        place: &dyn SandboxBackend,
        pattern: &str,
        root: &str,
        relative: &str,
        shown: &str,
    ) -> Result<String> {
        let glob = GlobPattern::new(pattern)?;
        let folder = absolute(root, relative)?;
        if Self::is_folder(place, &folder).await? != Some(true) {
            return Ok(format!(
                "Error: Path '{shown}' not found or is not a directory."
            ));
        }
        let entries: Vec<String> = if pattern.contains("**") || pattern.contains('/') {
            let body = format!("cd {} && find . ! -name . -print", quote(&folder));
            let (_, listed) = Self::capture(place, &body, LIST_MAX_BYTES).await?;
            String::from_utf8_lossy(&listed)
                .lines()
                .map(|line| line.strip_prefix("./").unwrap_or(line).to_string())
                .collect()
        } else {
            self.names(place, &folder)
                .await?
                .into_iter()
                .map(|name| name.trim_end_matches('/').to_string())
                .collect()
        };
        let mut matched: Vec<String> = entries
            .iter()
            .filter(|entry| glob.matches(entry))
            .map(|entry| joined(relative, entry))
            .filter(|entry| !own(root, relative, entry))
            .collect();
        matched.sort();
        if matched.is_empty() {
            return Ok("(no matches found)".into());
        }
        Ok(matched.join("\n"))
    }

    /// The `grep` tool.
    pub async fn tool_grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String> {
        let place = self.place();
        let (root, relative, outside) = self.search_root(place.as_ref(), path).await?;
        let found = self
            .grep_in(
                place.as_ref(),
                query,
                &root,
                &relative,
                case_sensitive,
                GrepLimits::DEFAULT,
            )
            .await?;
        Ok(prefixed(found, outside.as_deref()))
    }

    async fn grep_in(
        &self,
        place: &dyn SandboxBackend,
        query: &str,
        root: &str,
        relative: &str,
        case_sensitive: bool,
        limits: GrepLimits,
    ) -> Result<String> {
        let started = Instant::now();
        let pattern = if case_sensitive {
            query.to_string()
        } else {
            format!("(?i){query}")
        };
        let matcher = match regex::Regex::new(&pattern) {
            Ok(matcher) => matcher,
            Err(e) => return Ok(format!("Error running grep for '{query}': {e}")),
        };
        let start = absolute(root, relative)?;
        let named_file = Self::is_folder(place, &start).await? == Some(false);
        let mut skipped = GrepSkipped::default();
        let mut stopped: Option<String> = None;
        let mut files = if named_file {
            self.listed(place, root, &format!("find ./{} -prune", quote(relative)))
                .await?
        } else {
            let (files, folders) = self.walked(place, root, relative, &start).await?;
            skipped.folders = folders;
            files
        };
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if files.len() > limits.max_files {
            files.truncate(limits.max_files);
            stopped = Some(format!("after {} files", limits.max_files));
        }
        let mut matches: Vec<String> = Vec::new();
        let mut bytes_read = 0u64;
        let mut cut_at = None;
        let mut rest = files.into_iter().peekable();
        'batches: while rest.peek().is_some() {
            if started.elapsed() >= limits.max_time {
                stopped = Some(format!("after {} s", limits.max_time.as_secs_f64()));
                break;
            }
            let mut batch: Vec<Found> = Vec::new();
            let (mut size, mut text) = (0u64, 0usize);
            while let Some(file) = rest.peek() {
                let budget = limits.max_bytes.saturating_sub(bytes_read + size);
                if budget == 0 {
                    break;
                }
                if file.size > budget && !named_file {
                    skipped.large += 1;
                    rest.next();
                    continue;
                }
                let full = batch.len() >= BATCH_FILES
                    || (size + file.size > BATCH_BYTES && !batch.is_empty())
                    || text > BATCH_TEXT;
                if full {
                    break;
                }
                size += file.size.min(budget);
                text += file.path.len() + 8;
                batch.extend(rest.next());
            }
            if batch.is_empty() {
                if rest.peek().is_some() {
                    stopped = Some(format!("after {} bytes", limits.max_bytes));
                }
                break;
            }
            bytes_read += size;
            let most = limits.max_bytes;
            for (file, content) in self.contents(place, root, batch, most).await? {
                if content[..content.len().min(64 * 1024)].contains(&0) {
                    skipped.binary += 1;
                    continue;
                }
                let mut reader = std::io::Cursor::new(&content);
                let (mut line, mut number) = (Vec::new(), 0usize);
                while let Ok((true, cut)) =
                    read_capped_line(&mut reader, &mut line, GREP_LINE_MAX_BYTES)
                {
                    number += 1;
                    let text = String::from_utf8_lossy(&line);
                    if !matcher.is_match(&text) {
                        continue;
                    }
                    let mut shown = format!("{}:{number}: {}", file.path, text.trim());
                    if cut {
                        shown.push_str(&format!(
                            " [… line cut: only its first {GREP_LINE_MAX_BYTES} bytes are searched and shown]"
                        ));
                    }
                    matches.push(shown);
                    if matches.len() >= 100 {
                        matches.push("... (truncated at 100 matches)".into());
                        stopped = None;
                        cut_at = None;
                        break 'batches;
                    }
                }
                if file.size > most {
                    stopped = Some(format!("after {most} bytes"));
                    cut_at = Some(number);
                }
            }
        }
        if matches.is_empty() {
            matches.push("(no matches found)".into());
        }
        matches.extend(skipped.note(named_file));
        if let Some((stopped, line)) = stopped.as_ref().zip(cut_at) {
            matches.push(format!(
                "[search stopped {stopped}, in line {line}: the rest of the file was not searched; use `bash` to search it in parts]"
            ));
        } else if let Some(stopped) = stopped {
            matches.push(format!(
                "[search stopped {stopped}: files after that were not searched; narrow `path` or `pattern`]"
            ));
        }
        Ok(matches.join("\n"))
    }

    /// The regular files `find` names, with their sizes. `find` is a call without its action, run in `root`.
    async fn listed(
        &self,
        place: &dyn SandboxBackend,
        root: &str,
        find: &str,
    ) -> Result<Vec<Found>> {
        // A link counts when it leads to a regular file; `wc` leaves out what cannot be read.
        let body = format!(
            r"cd {} && {find} \( -type f -o -type l -exec test -f {{}} \; \) -exec wc -c {{}} +",
            quote(root)
        );
        let (_, listed) = Self::capture(place, &body, LIST_MAX_BYTES).await?;
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|line| {
                let (size, path) = line.trim_start().split_once(' ')?;
                Some(Found {
                    size: size.parse().ok()?,
                    // Only a path starts with `./`: the line of the totals does not.
                    path: path.trim_start().strip_prefix("./")?.to_string(),
                })
            })
            .collect())
    }

    /// The files a search of the folder `relative` reads, and the folders it leaves out.
    async fn walked(
        &self,
        place: &dyn SandboxBackend,
        root: &str,
        relative: &str,
        start: &str,
    ) -> Result<(Vec<Found>, Vec<String>)> {
        let from = if relative == "." {
            ".".to_string()
        } else {
            quote(&format!("./{relative}"))
        };
        let mut left_out = String::from(r"-name .git -o -name .hg -o -name .svn");
        if start == "/" {
            left_out.push_str(" -o -path ./proc -o -path ./sys -o -path ./dev");
        }
        let folders = format!(
            r"cd {} && find {from} -type d \( {left_out} \) -prune -print",
            quote(root)
        );
        let (_, folders) = Self::capture(place, &folders, LIST_MAX_BYTES).await?;
        let folders = String::from_utf8_lossy(&folders)
            .lines()
            .map(|line| line.strip_prefix("./").unwrap_or(line).to_string())
            .collect();
        let find = format!(r"find {from} -type d \( {left_out} \) -prune -o");
        let mut files = self.listed(place, root, &find).await?;
        files.retain(|file| !own(root, relative, &file.path));
        Ok((files, folders))
    }

    /// The contents of `batch`, at most `most` bytes of a file.
    async fn contents(
        &self,
        place: &dyn SandboxBackend,
        root: &str,
        batch: Vec<Found>,
        most: u64,
    ) -> Result<Vec<(Found, Vec<u8>)>> {
        let total: u64 = batch.iter().map(|file| file.size).sum();
        if total <= most {
            let names: Vec<String> = batch
                .iter()
                .map(|file| quote(&format!("./{}", file.path)))
                .collect();
            let body = format!("cd {} && cat {}", quote(root), names.join(" "));
            let (_, all) = Self::capture(place, &body, u64::MAX).await?;
            // The sizes tell the files apart, unless one changed since they were taken.
            if all.len() as u64 == total {
                let mut at = 0usize;
                return Ok(batch
                    .into_iter()
                    .map(|file| {
                        let end = at + file.size as usize;
                        let content = all[at..end].to_vec();
                        at = end;
                        (file, content)
                    })
                    .collect());
            }
        }
        let mut contents = Vec::new();
        for file in batch {
            let body = format!(
                "cd {} && head -c {most} {}",
                quote(root),
                quote(&format!("./{}", file.path))
            );
            let (status, content) = Self::capture(place, &body, u64::MAX).await?;
            if status == 0 {
                contents.push((file, content));
            }
        }
        Ok(contents)
    }
}

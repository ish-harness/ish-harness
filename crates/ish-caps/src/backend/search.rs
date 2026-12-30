//! `glob` and `grep` of a separate sandbox. Files are listed by `find` there and matched here, so a pattern means the
//! same on every sandbox. File contents travel in batches, each one file of its own.

use super::path::absolute;
use super::script::{self, quote, STATE_DIR};
use super::separate::{SeparateError, SeparateSandbox};
use super::SandboxBackend;
use crate::os_sandbox::{
    read_capped_line, search_stopped_note, GlobPattern, GrepLimits, GrepSkipped, Searched,
    GREP_LINE_MAX_BYTES,
};
use ish_data_plane::permissions::split_glob;
use std::time::Instant;

type Result<T, E = SeparateError> = std::result::Result<T, E>;

/// The longest file list a search takes from the sandbox.
const LIST_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The files of one batch: this many, and about this much content and command text.
const BATCH_FILES: usize = 500;
const BATCH_BYTES: u64 = 16 * 1024 * 1024;
const BATCH_TEXT: usize = 48 * 1024;

/// Each found line with the folder a search outside the working folder ran in; what is said about the search
/// stands as it is.
fn prefixed(mut found: Searched, folder: Option<&str>) -> String {
    if let Some(folder) = folder {
        let folder = folder.trim_end_matches('/');
        for line in &mut found.lines {
            *line = format!("{folder}/{line}");
        }
    }
    found.into_text()
}

/// `name` in the folder `folder`, itself relative to where the search runs.
fn joined(folder: &str, name: &str) -> String {
    if folder == "." {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

/// The files `find` tests that a caller named: a link counts when it leads to a regular file.
const LINKS_TO_FILES: &str = r"\( -type f -o -type l -exec test -f {} \; \)";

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
    /// The `glob` tool: a recursive pattern searches with the limits of `grep`, leaves out what it does and says
    /// where it stopped, as in a folder of this machine.
    pub async fn tool_glob(&self, pattern: &str, path: &str) -> Result<String> {
        self.glob_within(pattern, path, GrepLimits::DEFAULT).await
    }

    /// `Sandbox.glob`: paths relative to the working folder.
    pub async fn glob(&self, pattern: &str, path: &str) -> Result<String> {
        self.tool_glob(pattern, path).await
    }

    /// `Sandbox.grep`.
    pub async fn grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String> {
        self.tool_grep(query, path, case_sensitive).await
    }

    /// [`tool_glob`](Self::tool_glob) with its cost limits; each file and folder a recursive pattern is compared
    /// with counts as a file.
    async fn glob_within(&self, pattern: &str, path: &str, limits: GrepLimits) -> Result<String> {
        let place = self.place();
        let (root, relative, outside) = self.search_root(place.as_ref(), path).await?;
        let found = self
            .glob_in(place.as_ref(), pattern, &root, &relative, path, limits)
            .await?;
        Ok(prefixed(found, outside.as_deref()))
    }

    async fn glob_in(
        &self,
        place: &dyn SandboxBackend,
        pattern: &str,
        root: &str,
        relative: &str,
        shown: &str,
        limits: GrepLimits,
    ) -> Result<Searched> {
        // As a folder of this machine is searched.
        GlobPattern::new(pattern)?;
        let split = split_glob(pattern);
        let glob = GlobPattern::new(&split.pattern)?;
        let mut folder = absolute(root, relative)?;
        if Self::is_folder(place, &folder).await? != Some(true) {
            return Ok(Searched::note(format!(
                "Error: Path '{shown}' not found or is not a directory."
            )));
        }
        // What the call started in: a pattern that leads into ish's own files does not show them.
        let asked = relative;
        let under = split.walked(relative);
        if !split.folder.is_empty() {
            folder = absolute(root, &under)?;
            if Self::is_folder(place, &folder).await? != Some(true) {
                return Ok(Searched::note("(no matches found)".to_string()));
            }
        }
        let relative = under.as_str();
        let mut skipped = GrepSkipped::default();
        let mut stopped = None;
        // Paths relative to `folder`. A pattern of one folder lists all of it.
        let entries: Vec<String> = if split.pattern.contains("**") || split.pattern.contains('/') {
            let (entries, left_out, at) = Self::walked_for_glob(place, &folder, limits).await?;
            skipped.folders = left_out.iter().map(|name| joined(relative, name)).collect();
            stopped = at;
            entries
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
            .filter(|entry| !own(root, asked, entry))
            .collect();
        matched.sort();
        let mut found = Searched::lines(matched);
        if found.lines.is_empty() {
            found.notes.push("(no matches found)".into());
        }
        found.notes.extend(skipped.note(false));
        found
            .notes
            .extend(stopped.as_deref().map(search_stopped_note));
        Ok(found)
    }

    /// The files and folders under `folder` a recursive `glob` compares, the folders it leaves out, and where it
    /// stopped when it reached a limit.
    async fn walked_for_glob(
        place: &dyn SandboxBackend,
        folder: &str,
        limits: GrepLimits,
    ) -> Result<(Vec<String>, Vec<String>, Option<String>)> {
        let mut left_out = String::from("-name .git -o -name .hg -o -name .svn");
        if folder == "/" {
            left_out.push_str(" -o -path ./proc -o -path ./sys -o -path ./dev");
        }
        // A folder left out is said as `// NAME`, which no path starts like. Where there is a `timeout`, it ends a
        // walk that takes too long, and `//` alone says so.
        let body = format!(
            "cd {} || exit\n\
             limit=\n\
             timeout 1 true >/dev/null 2>&1 && limit='timeout {}'\n\
             {{ $limit find . ! -name . \\( -type d \\( {left_out} \\) -prune -exec echo // {{}} \\; -o -print \\) 2>/dev/null\n\
             case $? in 124|143) echo //;; esac; }} | head -n {}",
            quote(folder),
            limits.max_time.as_secs().max(1),
            limits.max_files + 1,
        );
        let (_, listed) = Self::capture(place, &body, LIST_MAX_BYTES).await?;
        let (mut entries, mut folders, mut stopped) = (Vec::new(), Vec::new(), None);
        let relative = |line: &str| line.strip_prefix("./").unwrap_or(line).to_string();
        for (at, line) in String::from_utf8_lossy(&listed).lines().enumerate() {
            if line == "//" {
                stopped = Some(format!("after {} s", limits.max_time.as_secs_f64()));
            } else if at >= limits.max_files {
                stopped = Some(format!("after {} files", limits.max_files));
            } else if let Some(folder) = line.strip_prefix("// ") {
                folders.push(relative(folder));
            } else {
                entries.push(relative(line));
            }
        }
        Ok((entries, folders, stopped))
    }

    /// The `grep` tool.
    pub async fn tool_grep(&self, query: &str, path: &str, case_sensitive: bool) -> Result<String> {
        let place = self.place();
        let (root, mut relative, outside) = self.search_root(place.as_ref(), path).await?;
        if outside.is_none() && relative != "." {
            relative = Self::followed(place.as_ref(), &root, relative, path).await?;
        }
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

    /// Where `relative` of the working folder `root` leads through its links, which is what the local tools search
    /// for a path a call names; one that leads out of the folder is refused as they refuse it.
    async fn followed(
        place: &dyn SandboxBackend,
        root: &str,
        relative: String,
        named: &str,
    ) -> Result<String> {
        let body = script::followed(root, &relative);
        let (status, real) = Self::capture(place, &body, LIST_MAX_BYTES).await?;
        match status {
            0 => Ok(String::from_utf8_lossy(&real).into_owned()),
            script::OUTSIDE => Err(SeparateError::Call(format!(
                "Access denied: '{named}' outside '{root}'."
            ))),
            // Nothing there: the search says so.
            _ => Ok(relative),
        }
    }

    async fn grep_in(
        &self,
        place: &dyn SandboxBackend,
        query: &str,
        root: &str,
        relative: &str,
        case_sensitive: bool,
        limits: GrepLimits,
    ) -> Result<Searched> {
        let started = Instant::now();
        let pattern = if case_sensitive {
            query.to_string()
        } else {
            format!("(?i){query}")
        };
        let matcher = match regex::Regex::new(&pattern) {
            Ok(matcher) => matcher,
            Err(e) => {
                return Ok(Searched::note(format!(
                    "Error running grep for '{query}': {e}"
                )))
            }
        };
        let start = absolute(root, relative)?;
        let named_file = Self::is_folder(place, &start).await? == Some(false);
        let mut skipped = GrepSkipped::default();
        let mut stopped: Option<String> = None;
        let mut files = if named_file {
            // A link the call names itself leads to its file.
            let find = format!("find ./{} -prune", quote(relative));
            self.listed(place, root, &find, LINKS_TO_FILES).await?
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
        let mut notes: Vec<String> = Vec::new();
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
                if (content.len() as u64) < file.size.min(most) {
                    notes.push(format!(
                        "[search stopped in {}: it became shorter or was removed while it was searched, after {} of its {} bytes; the rest was not searched]",
                        file.path,
                        content.len(),
                        file.size
                    ));
                }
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
                        notes.push("... (truncated at 100 matches)".into());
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
            notes.push("(no matches found)".into());
        }
        notes.extend(skipped.note(named_file));
        if let Some((stopped, line)) = stopped.as_ref().zip(cut_at) {
            notes.push(format!(
                "[search stopped {stopped}, in line {line}: the rest of the file was not searched; use `bash` to search it in parts]"
            ));
        } else if let Some(stopped) = stopped {
            notes.push(format!(
                "[search stopped {stopped}: files after that were not searched; narrow `path` or `pattern`]"
            ));
        }
        Ok(Searched {
            lines: matches,
            notes,
        })
    }

    /// The regular files `find` names, with their sizes. `find` is a call without its action, run in `root`.
    async fn listed(
        &self,
        place: &dyn SandboxBackend,
        root: &str,
        find: &str,
        which: &str,
    ) -> Result<Vec<Found>> {
        // `wc` leaves out what cannot be read.
        let body = format!(r"cd {} && {find} {which} -exec wc -c {{}} +", quote(root));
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
        // A search follows no link: what one leads to was not what was asked about.
        let mut files = self.listed(place, root, &find, "-type f").await?;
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
        // A larger batch is one large file, which one answer may not be able to bring (a container has a limit).
        if total <= most.min(BATCH_BYTES) {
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
            if let Some(content) = Self::in_parts(place, root, &file.path, most).await? {
                contents.push((file, content));
            }
        }
        Ok(contents)
    }

    /// The first `most` bytes of the file `path` under `root`, a part at a time; `None` when it cannot be read.
    async fn in_parts(
        place: &dyn SandboxBackend,
        root: &str,
        path: &str,
        most: u64,
    ) -> Result<Option<Vec<u8>>> {
        let file = quote(&format!("./{path}"));
        let mut content = Vec::new();
        loop {
            let part = (most - content.len() as u64).min(BATCH_BYTES);
            let body = format!(
                "cd {} && test -r {file} && tail -c +{} {file} | head -c {part}",
                quote(root),
                content.len() + 1
            );
            let (status, read) = Self::capture(place, &body, u64::MAX).await?;
            if status != 0 {
                // Removed after some of it was read: that part is searched, and said to be a part.
                return Ok((!content.is_empty()).then_some(content));
            }
            content.extend_from_slice(&read);
            if (read.len() as u64) < part || content.len() as u64 >= most {
                return Ok(Some(content));
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::script::STATE_DIR;
    use super::super::separate::{SeparateSandbox, SeparateSettings};
    use super::super::{
        BackendCommand, BackendError, BackendOutput, FileError, SandboxBackend, SandboxPlaces,
        Upload,
    };
    use crate::coding_tools::ToolSelection;
    use crate::os_sandbox::GrepLimits;
    use std::sync::Arc;

    /// This machine's shell as a sandbox, its state kept in a folder of the test's own and, where the test has one,
    /// with a folder of programs of its own first on `PATH`.
    #[derive(Debug, Clone)]
    struct Shell(std::path::PathBuf, Option<std::path::PathBuf>, Option<Cut>);

    /// What happens to `.0` once a part of it was read: cut to nothing, or removed when `.1`.
    #[derive(Debug, Clone)]
    struct Cut(std::path::PathBuf, bool);

    #[async_trait::async_trait]
    impl SandboxBackend for Shell {
        async fn execute(&self, asked: BackendCommand) -> Result<BackendOutput, BackendError> {
            let state = self.0.display().to_string();
            let path = match &self.1 {
                Some(programs) => format!("PATH='{}':$PATH\n", programs.display()),
                None => String::new(),
            };
            let done = tokio::process::Command::new("sh")
                .args(["-c", &(path + &asked.command.replace(STATE_DIR, &state))])
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .map_err(|e| BackendError::Failed(e.to_string()))?;
            if let Some(Cut(file, remove)) = &self.2 {
                if asked.command.contains("| head -c") && file.exists() {
                    match remove {
                        true => std::fs::remove_file(file).unwrap(),
                        false => std::fs::write(file, "").unwrap(),
                    }
                }
            }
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
            paths: Vec<String>,
        ) -> Result<Vec<Result<Vec<u8>, FileError>>, BackendError> {
            let state = self.0.display().to_string();
            Ok(paths
                .into_iter()
                .map(|path| {
                    std::fs::read(path.replace(STATE_DIR, &state))
                        .map_err(|e| FileError::Other(e.to_string()))
                })
                .collect())
        }
    }

    #[async_trait::async_trait]
    impl SandboxPlaces for Shell {
        fn place(&self, _: Option<&str>) -> Arc<dyn SandboxBackend> {
            Arc::new(self.clone())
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

    #[tokio::test]
    async fn a_found_name_that_looks_like_a_note_keeps_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (work, other) = (dir.path().join("work"), dir.path().join("other"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("(draft).txt"), "needle\n").unwrap();
        std::fs::write(other.join("Errors.md"), "needle\n").unwrap();
        let sandbox = SeparateSandbox::new(
            Arc::new(Shell(dir.path().join("state"), None, None)),
            SeparateSettings {
                working_dir: work.display().to_string(),
                default_timeout: None,
                folders: vec![],
            },
        )
        .unwrap();
        let at = other.display().to_string();
        assert_eq!(
            sandbox.tool_glob("*", &at).await.unwrap(),
            format!("{at}/(draft).txt\n{at}/Errors.md")
        );
        assert_eq!(
            sandbox.tool_grep("needle", &at, true).await.unwrap(),
            format!("{at}/(draft).txt:1: needle\n{at}/Errors.md:1: needle")
        );
        assert_eq!(
            sandbox.tool_grep("absent", &at, true).await.unwrap(),
            "(no matches found)"
        );
    }

    fn sandbox_in(work: &std::path::Path, shell: Shell) -> SeparateSandbox {
        let settings = SeparateSettings {
            working_dir: work.display().to_string(),
            default_timeout: None,
            folders: vec![],
        };
        SeparateSandbox::new(Arc::new(shell), settings).unwrap()
    }

    /// The three ways a caller runs a `glob`.
    #[derive(Clone, Copy)]
    enum Entry {
        ToolGlob,
        Glob,
        MountedTool,
    }

    async fn run(entry: Entry, sandbox: &SeparateSandbox, pattern: &str) -> String {
        match entry {
            Entry::ToolGlob => sandbox.tool_glob(pattern, ".").await.unwrap(),
            Entry::Glob => sandbox.glob(pattern, ".").await.unwrap(),
            Entry::MountedTool => {
                let selection = ToolSelection {
                    glob: true,
                    ..ToolSelection::default()
                };
                let tools = sandbox.coding_tools(&selection).tools;
                let glob = tools.iter().find(|tool| tool.name() == "glob").unwrap();
                glob.call(serde_json::json!({"pattern": pattern}))
                    .await
                    .unwrap()
            }
        }
    }

    /// `entry` leaves out what `grep` does and stops at its limits of files and of time, saying so.
    async fn has_greps_limits(entry: Entry) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (work, state) = (dir.path().join("work"), dir.path().join("state"));
        for folder in [".git", ".hg", ".svn", "sub"] {
            std::fs::create_dir_all(work.join(folder)).unwrap();
            std::fs::write(work.join(folder).join("a.log"), "x").unwrap();
        }
        let sandbox = sandbox_in(&work, Shell(state.clone(), None, None));
        let found = run(entry, &sandbox, "**/*.log").await;
        let mut lines: Vec<&str> = found.lines().collect();
        assert_eq!(lines.remove(0), "sub/a.log", "{found}");
        for folder in [".git", ".hg", ".svn"] {
            assert!(
                lines.len() == 1 && lines[0].contains(folder),
                "the folder {folder} is not said to be left out: {found}"
            );
        }

        // A `timeout` that says at once that the time is up.
        let programs = dir.path().join("programs");
        std::fs::create_dir(&programs).unwrap();
        let timeout = programs.join("timeout");
        std::fs::write(&timeout, "#!/bin/sh\n[ \"$2\" = true ] || exit 124\n").unwrap();
        std::fs::set_permissions(&timeout, std::fs::Permissions::from_mode(0o755)).unwrap();
        let late = sandbox_in(&work, Shell(state, Some(programs), None));
        assert_eq!(
            run(entry, &late, "**/*.log").await,
            "(no matches found)\n[search stopped after 30 s: files after that were not searched; narrow `path` or `pattern`]"
        );

        for at in 0..GrepLimits::DEFAULT.max_files {
            std::fs::File::create(work.join(format!("sub/{at}"))).unwrap();
        }
        let many = run(entry, &sandbox, "**/*.none").await;
        assert!(
            many.contains("[search stopped after 20000 files:"),
            "{many}"
        );
    }

    #[tokio::test]
    async fn tool_glob_has_greps_limits() {
        has_greps_limits(Entry::ToolGlob).await;
    }

    #[tokio::test]
    async fn glob_has_greps_limits() {
        has_greps_limits(Entry::Glob).await;
    }

    #[tokio::test]
    async fn the_mounted_glob_tool_has_greps_limits() {
        has_greps_limits(Entry::MountedTool).await;
    }

    #[tokio::test]
    async fn a_file_cut_or_removed_between_two_parts_is_said_to_be_partly_searched() {
        for remove in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("large.log");
            // Two parts of 16 MiB and a little more.
            let text = "needle\n".to_string() + &"filler\n".repeat(5_000_000);
            std::fs::write(&file, &text).unwrap();
            let sandbox = SeparateSandbox::new(
                Arc::new(Shell(
                    dir.path().join("state"),
                    None,
                    Some(Cut(file, remove)),
                )),
                SeparateSettings {
                    working_dir: dir.path().display().to_string(),
                    default_timeout: None,
                    folders: vec![],
                },
            )
            .unwrap();
            let said = sandbox.tool_grep("needle", ".", true).await.unwrap();
            assert!(said.contains("large.log:1: needle"), "{said}");
            let note = format!(
                "[search stopped in large.log: it became shorter or was removed while it was searched, after 16777216 of its {} bytes",
                text.len()
            );
            assert!(said.contains(&note), "{remove}: {said}");
        }
    }
}

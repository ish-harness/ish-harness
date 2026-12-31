//! What a `write` or `edit` call would change, worked out without changing anything: the difference a permission
//! request shows.
//!
//! The new text comes from the function the `edit` tool itself uses, and the path from the rule the tools use, so
//! what is shown is what the call does to the file as it is now. The file may change while the request waits:
//! [`ChangePreview::is_current`] says whether what was shown still holds.

use crate::coding_tools::{mutating_call, MutatingCall};
use crate::file_tools::{apply_edits, Current, Interrupt};
use crate::os_sandbox::LocalSandbox;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

/// The largest file whose text is compared; the change of a larger one is described.
pub const PREVIEW_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// The most bytes of difference shown.
pub const PREVIEW_MAX_DIFF_BYTES: usize = 64 * 1024;
/// The most characters of one line shown.
pub const PREVIEW_MAX_LINE_CHARS: usize = 2_000;
/// Both texts are given whole up to this many bytes together.
pub const PREVIEW_MAX_TEXT_BYTES: usize = 256 * 1024;
/// Unchanged lines around a change.
const CONTEXT: usize = 3;
/// Lines of both sides multiplied: up to here the shortest difference is looked for.
const MAX_COMPARED: usize = 4_000_000;

/// What becomes of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Create,
    Modify,
    /// The file already holds exactly this.
    Unchanged,
}

/// The change one call would make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangePreview {
    /// The file that would be written: absolute, links resolved. It differs from what the call names when the name
    /// leads through a link.
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// The difference as unified-diff hunks (no file header), at most [`PREVIEW_MAX_DIFF_BYTES`].
    pub hunks: String,
    /// Part of the difference is not in `hunks`.
    pub truncated: bool,
    /// Lines added and removed, whole; `None` when the file's text could not be compared.
    pub lines: Option<(usize, usize)>,
    /// Both texts (the old one `None` for a new file), when they are small enough to give whole.
    pub texts: Option<(Option<String>, String)>,
    /// A changed line holds characters that show as nothing or reorder the text around them.
    pub hidden_characters: bool,
    /// What the reader must know besides the difference: the file is binary, too large, or cannot be read.
    pub note: Option<String>,
    /// The file on the disk is not text.
    pub binary: bool,
    before: Before,
}

/// What tells the file's content at the time of the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Before {
    Missing,
    Hash([u8; 32]),
    /// Not read: size only.
    Size(u64),
    Unknown,
}

fn before_of(current: &Current) -> Before {
    match current {
        Current::Missing => Before::Missing,
        Current::Bytes(bytes) => Before::Hash(Sha256::digest(bytes).into()),
        Current::Large(size) => Before::Size(*size),
        Current::Unreadable(_) => Before::Unknown,
    }
}

impl LocalSandbox {
    /// The change a call to `write` or `edit` would make; `Ok(None)` for another tool. `Err` is the message with
    /// which the tool would refuse the call: a path outside the workspace, a folder, an edit that does not apply.
    /// `arguments` are the call's under the names the tool declares.
    pub fn preview_change(
        &self,
        tool: &str,
        arguments: &Value,
    ) -> Result<Option<ChangePreview>, String> {
        if !matches!(tool, "write" | "edit") {
            return Ok(None);
        }
        let call = mutating_call(tool, arguments)?;
        let (MutatingCall::Write { path, .. } | MutatingCall::Edit { path, .. }) = &call else {
            return Ok(None);
        };
        let (resolved, current) = self.before_change(path, PREVIEW_MAX_FILE_BYTES)?;
        if let MutatingCall::Write { content, .. } = &call {
            self.refuse_hidden(&resolved, path, content)?;
        }
        preview(&call, resolved, current).map(Some)
    }

    /// [`Self::preview_change`] against `current` in place of the file on disk: the text an editor holds (`None`: it
    /// has no such file).
    pub fn preview_change_of(
        &self,
        tool: &str,
        arguments: &Value,
        current: Option<&str>,
    ) -> Result<Option<ChangePreview>, String> {
        if !matches!(tool, "write" | "edit") {
            return Ok(None);
        }
        let call = mutating_call(tool, arguments)?;
        let (MutatingCall::Write { path, .. } | MutatingCall::Edit { path, .. }) = &call else {
            return Ok(None);
        };
        let resolved = self.tool_path(path)?;
        if let MutatingCall::Write { content, .. } = &call {
            let held = current.map_or(0, crate::hidden_text::marks);
            crate::hidden_text::refuse_write(path, content, held)?;
        }
        let current = current.map_or(Current::Missing, held);
        preview(&call, resolved, current).map(Some)
    }
}

/// The text an editor holds, as a file read for a preview.
fn held(text: &str) -> Current {
    match text.len() as u64 {
        size if size > PREVIEW_MAX_FILE_BYTES => Current::Large(size),
        _ => Current::Bytes(text.as_bytes().to_vec()),
    }
}

impl ChangePreview {
    /// [`Self::is_current`] for a preview made of the text an editor holds, which is `current` now.
    pub fn is_current_of(&self, sandbox: &LocalSandbox, name: &str, current: &str) -> bool {
        sandbox
            .tool_path(name)
            .is_ok_and(|path| path == self.path && before_of(&held(current)) == self.before)
    }

    /// Whether the file still holds what it held when this was made, and `name` still leads to it. `false` when that
    /// cannot be told.
    pub fn is_current(&self, sandbox: &LocalSandbox, name: &str) -> bool {
        sandbox
            .before_change(name, PREVIEW_MAX_FILE_BYTES)
            .is_ok_and(|(path, current)| {
                path == self.path
                    && self.before != Before::Unknown
                    && before_of(&current) == self.before
            })
    }
}

fn preview(call: &MutatingCall, path: PathBuf, current: Current) -> Result<ChangePreview, String> {
    let before = before_of(&current);
    let undescribed = |note: String, hunks: String, truncated: bool| ChangePreview {
        path: path.clone(),
        kind: ChangeKind::Modify,
        hidden_characters: hunks.chars().any(shows_nothing),
        hunks,
        truncated,
        lines: None,
        texts: None,
        note: Some(note),
        binary: false,
        before: before.clone(),
    };
    let old = match current {
        Current::Missing => None,
        Current::Bytes(bytes) => Some(bytes),
        Current::Large(_) | Current::Unreadable(_) => {
            // The file's own text is not at hand: what the call puts in is.
            let (note, removed) = match &current {
                Current::Large(size) => (
                    format!("the file is large ({size} bytes); only the call's own text is shown"),
                    true,
                ),
                Current::Unreadable(why) => (format!("the file cannot be read: {why}"), false),
                _ => unreachable!("matched above"),
            };
            return match call {
                MutatingCall::Edit { .. } if !removed => Err(note),
                MutatingCall::Edit { edits, .. } => {
                    let mut out = Shown::preview();
                    for edit in edits {
                        out.line("@@ a replacement @@");
                        for line in lines_of(&edit.old_string) {
                            out.marked('-', line);
                        }
                        for line in lines_of(&edit.new_string) {
                            out.marked('+', line);
                        }
                    }
                    Ok(undescribed(note, out.text, out.cut))
                }
                MutatingCall::Write { content, .. } => {
                    let mut out = Shown::preview();
                    out.line("@@ the whole file is replaced @@");
                    for line in lines_of(content) {
                        out.marked('+', line);
                    }
                    Ok(undescribed(note, out.text, out.cut))
                }
                MutatingCall::Bash { .. } => Err("not a change of a file".into()),
            };
        }
    };
    let old_text = match old {
        None => None,
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) => {
                let size = error.as_bytes().len();
                let MutatingCall::Write { content, .. } = call else {
                    return Err("the file is not valid UTF-8; edit works on text files.".into());
                };
                let mut out = Shown::preview();
                out.line("@@ the whole file is replaced @@");
                for line in lines_of(content) {
                    out.marked('+', line);
                }
                let note = format!("the file is not text ({size} bytes); all of it is replaced");
                return Ok(ChangePreview {
                    binary: true,
                    ..undescribed(note, out.text, out.cut)
                });
            }
        },
    };
    let new_text = match call {
        MutatingCall::Write { content, .. } => content.clone(),
        MutatingCall::Edit { path: name, edits } => {
            let Some(old) = &old_text else {
                return Err(format!("'{name}' not found."));
            };
            apply_edits(name, old, edits, &Interrupt::default())?.0
        }
        MutatingCall::Bash { .. } => return Err("not a change of a file".into()),
    };
    let kind = match &old_text {
        None => ChangeKind::Create,
        Some(old) if *old == new_text => ChangeKind::Unchanged,
        Some(_) => ChangeKind::Modify,
    };
    let difference = difference(
        old_text.as_deref().unwrap_or(""),
        &new_text,
        Shown::preview(),
    );
    let small = old_text.as_ref().map_or(0, String::len) + new_text.len() <= PREVIEW_MAX_TEXT_BYTES;
    Ok(ChangePreview {
        path,
        kind,
        hunks: difference.shown.text,
        truncated: difference.shown.cut,
        lines: Some((difference.added, difference.removed)),
        hidden_characters: difference.hidden,
        texts: small.then_some((old_text, new_text)),
        note: None,
        binary: false,
        before,
    })
}

fn shows_nothing(character: char) -> bool {
    !matches!(character, '\n' | '\r' | '\t') && crate::command_rule::hidden(character)
}

/// The lines of `text`, each with its line end.
fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive('\n')
}

/// Text that stops growing at the limit.
struct Shown {
    text: String,
    cut: bool,
    full: bool,
    max_bytes: usize,
    max_line_chars: usize,
}

impl Shown {
    fn new(max_bytes: usize, max_line_chars: usize) -> Self {
        Self {
            text: String::new(),
            cut: false,
            full: false,
            max_bytes,
            max_line_chars,
        }
    }

    fn preview() -> Self {
        Self::new(PREVIEW_MAX_DIFF_BYTES, PREVIEW_MAX_LINE_CHARS)
    }

    fn line(&mut self, line: &str) {
        if self.full || self.text.len() + line.len() + 1 > self.max_bytes {
            self.full = true;
            self.cut = true;
            return;
        }
        self.text.push_str(line);
        self.text.push('\n');
    }

    /// A line of the file after its mark (`-`, `+` or a space); one without a line end says so, as `diff` does.
    fn marked(&mut self, mark: char, line: &str) {
        let (body, ended) = match line.strip_suffix('\n') {
            Some(body) => (body, true),
            None => (line, false),
        };
        let mut shown = String::from(mark);
        match body.char_indices().nth(self.max_line_chars) {
            Some((at, _)) => {
                shown.push_str(&body[..at]);
                shown.push('…');
                self.cut = true;
            }
            None => shown.push_str(body),
        }
        self.line(&shown);
        if !ended {
            self.line("\\ No newline at end of file");
        }
    }
}

struct Difference {
    shown: Shown,
    added: usize,
    removed: usize,
    hidden: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Same,
    Remove,
    Add,
}

/// The steps from `old` to `new`, line by line.
fn steps(old: &[&str], new: &[&str]) -> Vec<Step> {
    let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    let mut out = vec![Step::Same; start];
    if a.len().saturating_mul(b.len()) > MAX_COMPARED {
        out.extend(std::iter::repeat_n(Step::Remove, a.len()));
        out.extend(std::iter::repeat_n(Step::Add, b.len()));
    } else {
        // Longest common subsequence: `common[i][j]` of `a[i..]` and `b[j..]`.
        let width = b.len() + 1;
        let mut common = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                common[i * width + j] = if a[i] == b[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                out.push(Step::Same);
                (i, j) = (i + 1, j + 1);
            } else if i < a.len()
                && (j == b.len() || common[(i + 1) * width + j] >= common[i * width + j + 1])
            {
                out.push(Step::Remove);
                i += 1;
            } else {
                out.push(Step::Add);
                j += 1;
            }
        }
    }
    out.extend(std::iter::repeat_n(Step::Same, end));
    out
}

/// The unified-diff hunks from one text to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineDiff {
    /// Every line whole; `None` when they take more than the bytes allowed.
    pub hunks: Option<String>,
    pub added: usize,
    pub removed: usize,
}

/// The difference between two texts line by line, as hunks that `git apply` takes.
pub fn line_diff(old: &str, new: &str, max_bytes: usize) -> LineDiff {
    let found = difference(old, new, Shown::new(max_bytes, usize::MAX));
    LineDiff {
        hunks: (!found.shown.cut).then_some(found.shown.text),
        added: found.added,
        removed: found.removed,
    }
}

fn difference(old: &str, new: &str, shown: Shown) -> Difference {
    let old: Vec<&str> = lines_of(old).collect();
    let new: Vec<&str> = lines_of(new).collect();
    let steps = steps(&old, &new);
    let mut result = Difference {
        shown,
        added: steps.iter().filter(|s| **s == Step::Add).count(),
        removed: steps.iter().filter(|s| **s == Step::Remove).count(),
        hidden: false,
    };
    let changed: Vec<usize> = (0..steps.len())
        .filter(|at| steps[*at] != Step::Same)
        .collect();
    // Where each step stands in the two texts.
    let mut places = Vec::with_capacity(steps.len());
    let (mut i, mut j) = (0, 0);
    for step in &steps {
        places.push((i, j));
        i += usize::from(*step != Step::Add);
        j += usize::from(*step != Step::Remove);
    }
    let mut next = 0;
    while next < changed.len() {
        // Changes with at most twice the context between them share a hunk.
        let first = changed[next].saturating_sub(CONTEXT);
        let mut last = changed[next];
        while next < changed.len() && changed[next] <= last + 2 * CONTEXT + 1 {
            last = changed[next];
            next += 1;
        }
        let range = first..(last + CONTEXT + 1).min(steps.len());
        let count = |other: Step| range.clone().filter(|at| steps[*at] != other).count();
        let (removed, added) = (count(Step::Add), count(Step::Remove));
        let (i, j) = places[first];
        // As git writes it: an empty side is named by the line before it, one line has no count.
        let at = |line: usize, count: usize| match count {
            0 => format!("{line},0"),
            1 => format!("{}", line + 1),
            _ => format!("{},{count}", line + 1),
        };
        let (before, after) = (at(i, removed), at(j, added));
        result.shown.line(&format!("@@ -{before} +{after} @@"));
        for at in range {
            let (i, j) = places[at];
            let (mark, line) = match steps[at] {
                Step::Same => (' ', old[i]),
                Step::Remove => ('-', old[i]),
                Step::Add => ('+', new[j]),
            };
            result.hidden |= steps[at] != Step::Same && line.chars().any(shows_nothing);
            result.shown.marked(mark, line);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Work {
        dir: tempfile::TempDir,
        sandbox: LocalSandbox,
    }

    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
        let sandbox = LocalSandbox::new(&root.to_string_lossy());
        Work { dir, sandbox }
    }

    impl Work {
        fn path(&self, name: &str) -> PathBuf {
            self.sandbox.root_dir.join(name)
        }
        fn write(&self, path: &str, content: &str) -> Result<ChangePreview, String> {
            self.sandbox
                .preview_change("write", &json!({"path": path, "content": content}))
                .map(Option::unwrap)
        }
        fn edit(&self, path: &str, old: &str, new: &str) -> Result<ChangePreview, String> {
            let edits = json!([{"old_string": old, "new_string": new}]);
            self.sandbox
                .preview_change("edit", &json!({"path": path, "edits": edits}))
                .map(Option::unwrap)
        }
    }

    #[test]
    fn an_edit_shows_the_lines_it_changes_and_changes_nothing() {
        let work = work();
        let shown = work.edit("a.txt", "three\n", "3\n3b\n").unwrap();
        assert_eq!(
            shown.hunks,
            "@@ -1,6 +1,7 @@\n one\n two\n-three\n+3\n+3b\n four\n five\n six\n"
        );
        assert_eq!(shown.lines, Some((2, 1)));
        assert_eq!(shown.kind, ChangeKind::Modify);
        assert_eq!(shown.path, work.path("a.txt"));
        assert!(!shown.truncated && shown.note.is_none());
        let after = shown.texts.clone().unwrap().1;
        let file = || std::fs::read_to_string(work.path("a.txt")).unwrap();
        assert_eq!(file(), "one\ntwo\nthree\nfour\nfive\nsix\n");
        // The tool then writes exactly what was shown.
        let edits = [crate::EditSpec {
            old_string: "three\n".into(),
            new_string: "3\n3b\n".into(),
        }];
        assert!(shown.is_current(&work.sandbox, "a.txt"));
        work.sandbox.tool_edit("a.txt", &edits).unwrap();
        assert_eq!(file(), after);
        assert!(!shown.is_current(&work.sandbox, "a.txt"));
    }

    #[test]
    fn a_change_that_would_overwrite_what_was_hidden_has_no_preview() {
        let work = work();
        let hidden = "is still in the file";
        let refused = work.write("a.txt", "one\n[redacted]\n").unwrap_err();
        assert!(refused.contains(hidden), "{refused}");
        let refused = work.edit("a.txt", "two", "[redacted]").unwrap_err();
        assert!(refused.contains(hidden), "{refused}");
        let of = |held| {
            let call = json!({"path": "a.txt", "content": "[redacted]"});
            work.sandbox.preview_change_of("write", &call, held)
        };
        assert!(of(Some("two")).is_err() && of(None).is_err());
        assert!(of(Some("[redacted]\ntwo")).is_ok());
    }

    #[test]
    fn a_new_file_is_shown_whole_and_not_made() {
        let work = work();
        let shown = work.write("new/deep/b.txt", "x\ny").unwrap();
        assert_eq!(shown.kind, ChangeKind::Create);
        assert_eq!(
            shown.hunks,
            "@@ -0,0 +1,2 @@\n+x\n+y\n\\ No newline at end of file\n"
        );
        assert_eq!(shown.texts, Some((None, "x\ny".into())));
        assert!(!work.path("new").exists());
        assert!(shown.is_current(&work.sandbox, "new/deep/b.txt"));
        std::fs::create_dir_all(work.path("new/deep")).unwrap();
        std::fs::write(work.path("new/deep/b.txt"), "").unwrap();
        assert!(!shown.is_current(&work.sandbox, "new/deep/b.txt"));
    }

    #[test]
    fn a_write_shows_the_difference_only() {
        let work = work();
        let same = work
            .write("a.txt", "one\ntwo\nthree\nfour\nfive\nsix\n")
            .unwrap();
        assert_eq!(
            (same.kind, same.hunks.as_str()),
            (ChangeKind::Unchanged, "")
        );
        let long: String = (0..100).map(|n| format!("{n}\n")).collect();
        std::fs::write(work.path("long.txt"), &long).unwrap();
        let changed = long.replace("\n5\n", "\nfive\n").replace("\n90\n", "\n");
        let shown = work.write("long.txt", &changed).unwrap();
        assert_eq!(
            shown.hunks,
            "@@ -3,7 +3,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n@@ -88,7 +88,6 @@\n 87\n 88\n 89\n-90\n 91\n 92\n 93\n"
        );
        // Only the line end at the end of the file.
        let shown = work
            .write("a.txt", "one\ntwo\nthree\nfour\nfive\nsix")
            .unwrap();
        assert!(shown
            .hunks
            .ends_with("-six\n+six\n\\ No newline at end of file\n"));
    }

    #[test]
    fn what_the_tool_would_refuse_is_refused_with_its_message() {
        let work = work();
        std::fs::write(work.dir.path().join("secret"), "SECRET").unwrap();
        for result in [
            work.write("../secret", "x"),
            work.edit("../secret", "SECRET", "x"),
            work.write("sub", "x"),
            work.edit("missing.txt", "a", "b"),
            work.edit("a.txt", "seven", "7"),
            work.edit("a.txt", "", "7"),
        ] {
            let error = result.unwrap_err();
            assert!(!error.contains("SECRET"), "{error}");
        }
        let edits = work
            .sandbox
            .preview_change("edit", &json!({"path": "a.txt", "edits": []}));
        assert!(edits.is_err());
        assert_eq!(
            work.sandbox
                .preview_change("bash", &json!({"command": "x"})),
            Ok(None)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_shown_by_the_file_it_leads_to_and_never_read_outside() {
        let work = work();
        let link = |target: &std::path::Path, name: &str| {
            std::os::unix::fs::symlink(target, work.path(name)).unwrap();
        };
        std::fs::write(work.dir.path().join("secret"), "SECRET").unwrap();
        link(&work.path("a.txt"), "inside");
        link(&work.dir.path().join("secret"), "outside");
        link(&work.dir.path().join("none"), "dangling");
        assert_eq!(work.write("inside", "x").unwrap().path, work.path("a.txt"));
        for name in ["outside", "dangling"] {
            let error = work.write(name, "x").unwrap_err();
            assert!(!error.contains("SECRET"), "{error}");
        }
        // A link that leads elsewhere by the time of the answer.
        let shown = work.write("inside", "x").unwrap();
        std::fs::remove_file(work.path("inside")).unwrap();
        std::fs::copy(work.path("a.txt"), work.path("sub/same")).unwrap();
        link(&work.path("sub/same"), "inside");
        assert!(!shown.is_current(&work.sandbox, "inside"));
        // A pipe does not stop the preview.
        let fifo = std::ffi::CString::new(work.path("fifo").to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(work.write("fifo", "x").unwrap_err().contains("FIFO"));
    }

    #[test]
    fn a_file_that_cannot_be_shown_is_described() {
        let work = work();
        std::fs::write(work.path("bin"), [0xff, 0xfe, 0, 1]).unwrap();
        let shown = work.write("bin", "text\n").unwrap();
        assert!(shown.note.unwrap().contains("not text (4 bytes)"));
        assert_eq!(shown.hunks, "@@ the whole file is replaced @@\n+text\n");
        assert!(work.edit("bin", "a", "b").is_err());

        let large = std::fs::File::create(work.path("large")).unwrap();
        large.set_len(PREVIEW_MAX_FILE_BYTES + 1).unwrap();
        let shown = work.edit("large", "old", "new").unwrap();
        assert!(shown.note.as_ref().unwrap().contains("large"));
        assert_eq!(shown.hunks, "@@ a replacement @@\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file\n");
        assert_eq!(shown.lines, None);

        // A file without read permission (the superuser can read any, so the state is given).
        let call = |tool: &str| {
            mutating_call(
                tool,
                &json!({"path": "p", "content": "c", "old_string": "a", "new_string": "b"}),
            )
            .unwrap()
        };
        let unreadable = || Current::Unreadable("Permission denied".into());
        let shown = preview(&call("write"), "p".into(), unreadable()).unwrap();
        assert!(shown.note.as_ref().unwrap().contains("cannot be read"));
        assert!(!shown.is_current(&work.sandbox, "p"));
        assert!(preview(&call("edit"), "p".into(), unreadable()).is_err());
    }

    #[test]
    fn the_preview_is_bounded_and_says_when_it_is_cut() {
        let work = work();
        let many: String = (0..100_000).map(|n| format!("line {n}\n")).collect();
        let started = std::time::Instant::now();
        let shown = work.write("a.txt", &many).unwrap();
        assert!(shown.truncated && shown.hunks.len() <= PREVIEW_MAX_DIFF_BYTES);
        assert_eq!(shown.lines, Some((100_000, 6)));
        assert_eq!(shown.texts, None);
        // Two unlike texts of many lines are not compared line by line.
        std::fs::write(work.path("b.txt"), many.replace("line", "row")).unwrap();
        assert_eq!(
            work.write("b.txt", &many).unwrap().lines,
            Some((100_000, 100_000))
        );
        assert!(started.elapsed().as_secs() < 20);
        let wide = work.write("w.txt", &"é".repeat(5_000)).unwrap();
        assert!(wide.truncated && wide.hunks.contains('…'));
    }

    #[test]
    fn hidden_characters_in_a_change_are_reported() {
        let work = work();
        assert!(
            work.write("n.txt", "a\u{202e}b\n")
                .unwrap()
                .hidden_characters
        );
        assert!(
            work.write("n.txt", "a\u{1b}[2J\n")
                .unwrap()
                .hidden_characters
        );
        assert!(
            !work
                .write("n.txt", "a\tb\r\nünï\n")
                .unwrap()
                .hidden_characters
        );
        // Not in lines the change leaves alone.
        std::fs::write(work.path("h.txt"), "\u{200b}\nx\n").unwrap();
        assert!(!work.edit("h.txt", "x", "y").unwrap().hidden_characters);
    }

    /// An editor's unsaved text is what a delegated call changes.
    #[test]
    fn a_change_is_shown_against_the_text_an_editor_holds() {
        let work = work();
        let call =
            json!({"path": "a.txt", "edits": [{"old_string": "unsaved", "new_string": "x"}]});
        assert!(work.sandbox.preview_change("edit", &call).is_err());
        let shown = work
            .sandbox
            .preview_change_of("edit", &call, Some("unsaved\n"))
            .unwrap()
            .unwrap();
        assert_eq!(shown.hunks, "@@ -1 +1 @@\n-unsaved\n+x\n");
        let call = json!({"path": "../x", "content": "y"});
        assert!(work
            .sandbox
            .preview_change_of("write", &call, None)
            .is_err());
    }

    /// Applied to the old lines, the shown steps give the new ones, for many small texts.
    #[test]
    fn the_steps_lead_from_the_old_text_to_the_new_one() {
        for seed in 0..4_000usize {
            let text = |mut n: usize| {
                let mut lines = Vec::new();
                while n > 0 {
                    lines.push(["a\n", "b\n", "c\n"][n % 3]);
                    n /= 3;
                }
                lines
            };
            let (old, new) = (text(seed % 81), text(seed * 7919 % 729));
            let (mut i, mut j, mut built) = (0, 0, Vec::new());
            for step in steps(&old, &new) {
                match step {
                    Step::Same => {
                        assert_eq!(old[i], new[j]);
                        built.push(old[i]);
                        (i, j) = (i + 1, j + 1);
                    }
                    Step::Remove => i += 1,
                    Step::Add => {
                        built.push(new[j]);
                        j += 1;
                    }
                }
            }
            assert_eq!((i, built), (old.len(), new));
        }
    }

    #[test]
    fn a_line_diff_is_whole_or_says_that_it_is_too_long() {
        let long = "x".repeat(PREVIEW_MAX_LINE_CHARS * 2);
        let new = format!("a\n{long}\n");
        let hunks = format!("@@ -1,2 +1,2 @@\n a\n-b\n+{long}\n");
        let whole = LineDiff {
            hunks: Some(hunks.clone()),
            added: 1,
            removed: 1,
        };
        assert_eq!(line_diff("a\nb\n", &new, hunks.len()), whole);
        let cut = LineDiff {
            hunks: None,
            ..whole
        };
        assert_eq!(line_diff("a\nb\n", &new, hunks.len() - 1), cut);
    }
}

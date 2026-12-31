//! The files a session changed, with their diffs.
//!
//! A file is compared as it was before the session's first change of it and as the session left it
//! with its last one: a file that ends as it began is not listed. The diffs read as git prints
//! them, so `git apply` takes them (but for one of a binary file, which only says that it differs).

use super::objects::Objects;
use super::reasons::{Fault, Why};
use super::restore::{chains, place, Chain};
use super::scan::{is_still, look, Keep, Seen};
use super::spot::Spot;
use super::tracker::{no_checkpoint, ChangeTracker};
use super::{paths, Certainty, ContentId, Limits, State};
use ish_data_plane::events::{Attribution, RecordReason};
use ish_data_plane::redact::Redactor;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// How long the comparison of all files together may take.
const ALL_TIME: Duration = Duration::from_secs(5);
/// A file this many times longer than the diff text allowed for it is not compared.
const COMPARED: u64 = 16;
/// What became of a file from its first change to its last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Created,
    Modified,
    Deleted,
}

/// One file a session changed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangedFile {
    /// The session's folder that holds it; `None` outside all of them.
    pub folder: Option<String>,
    /// Its path in the folder, with `/`; the whole path outside.
    pub path: String,
    pub status: FileStatus,
    pub certainty: Certainty,
    pub attribution: Attribution,
    /// Something else changed the file between two changes of the session: the diff holds that too.
    pub mixed: bool,
    /// The file is not as the session left it any more, or there was no time to find out.
    pub changed_since: bool,
    pub binary: bool,
    /// Lines added and removed; `None` without a diff.
    pub added: Option<usize>,
    pub removed: Option<usize>,
    /// A diff as git prints it.
    pub diff: Option<String>,
    /// The diff holds `[redacted]` in place of a secret: it cannot be applied.
    pub masked: bool,
    /// Why there is no diff text, or not all of it. `None` without a text: git would print none,
    /// since only permissions changed that it does not keep.
    pub omitted: Option<Why>,
    /// The checkpoints whose turns changed it.
    pub checkpoints: Vec<i64>,
}

/// The files a session changed.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SessionChanges {
    pub files: Vec<ChangedFile>,
    /// There are more files than were asked for.
    pub truncated: bool,
    /// Commands whose changes are not known, with the reason.
    pub unknown: Vec<Why>,
    /// Folders in which something a command changed is not recorded, one entry each, with the
    /// reason: they are not watched, or git ignores some of their files.
    pub not_recorded: Vec<(String, Why)>,
}

/// What [`ChangeTracker::changes`] is to tell.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Asked {
    /// The most files.
    pub(crate) files: usize,
    /// With the text of their diffs; without it only the lines are counted.
    pub(crate) diff: bool,
}

/// A file the session changed, before its diff is made.
struct Pair {
    chain: Chain,
    changed_since: bool,
}

impl Pair {
    fn before(&self) -> &State {
        &self.chain.first
    }

    fn after(&self) -> &State {
        &self.chain.last
    }
}

impl ChangeTracker {
    /// The files the session changed since `since` (a checkpoint; `None`: since it began), by
    /// path.
    ///
    /// Only the journal is asked under the tracker's lock: the files are read and compared while
    /// the session's calls go on, within a time all of them share.
    pub(crate) fn changes(
        &self,
        since: Option<i64>,
        asked: Asked,
    ) -> Result<SessionChanges, Fault> {
        let inner = &self.inner;
        let since = since.unwrap_or(0);
        let (journal, folders) = {
            let mut live = inner.lock()?;
            inner.catch_up(&mut live)?;
            (live.journal.clone(), live.stored_folders.clone())
        };
        if since != 0 && !journal.checkpoints()?.iter().any(|row| row.seq == since) {
            return Err(no_checkpoint(since));
        }
        let mut chains = chains(journal.changes(since)?);
        chains.retain(|chain| !chain.first.same(&chain.last));
        chains.sort_by_cached_key(|chain| place(&chain.path, &folders));
        let truncated = chains.len() > asked.files;
        chains.truncate(asked.files);
        let mut unknown: Vec<Why> = Vec::new();
        let mut not_recorded: Vec<(String, Why)> = Vec::new();
        let mut watched = BTreeSet::new();
        for command in journal.commands(since, false)? {
            unknown.extend(command.unknown.filter(|why| !unknown.contains(why)));
            let gaps = command.unwatched.into_iter();
            for gap in gaps.map(|(path, why)| (paths::shown(&path), why)) {
                if !not_recorded.contains(&gap) {
                    not_recorded.push(gap);
                }
            }
            let heads: BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&command.heads).unwrap_or_default();
            watched.extend(heads.into_keys());
        }
        for folder in watched {
            if !not_recorded.iter().any(|(path, _)| *path == folder) {
                let why = "commands are not watched in the files git ignores";
                not_recorded.push((folder, Why::known(RecordReason::Ignored, why)));
            }
        }
        not_recorded.sort_by(|a, b| a.0.cmp(&b.0));
        // what the last look at the workspace knows of them
        let known: Vec<Option<Seen>> = {
            let live = inner.lock()?;
            let view = live.last.as_ref().map(|last| &last.view);
            let known = |chain: &Chain| view?.get(&chain.path)?.proof_of(&chain.last);
            chains.iter().map(known).collect()
        };
        let mut maker = Maker {
            objects: &inner.objects,
            limits: &inner.limits,
            folders: &folders,
            masker: inner.objects.text_masker(),
            began: Instant::now(),
            bytes: 0,
            texts: asked.diff,
        };
        let pairs: Vec<Pair> = chains
            .into_iter()
            .zip(known)
            .map(|(chain, known)| Pair {
                changed_since: !maker.is_there_still(&chain, known),
                chain,
            })
            .collect();
        Ok(SessionChanges {
            files: pairs.iter().map(|pair| maker.file(pair)).collect(),
            truncated,
            unknown,
            not_recorded,
        })
    }
}

/// What a file held, for a diff.
enum Side {
    Absent,
    Text(String),
    Binary,
}

struct Maker<'a> {
    objects: &'a Objects,
    limits: &'a Limits,
    folders: &'a [Vec<u8>],
    masker: Option<Redactor>,
    began: Instant,
    /// The diff text made so far.
    bytes: usize,
    /// The text is wanted, and not only how many lines changed.
    texts: bool,
}

/// A diff of one file: its text, and what is said beside it.
#[derive(Default)]
struct Made {
    text: Option<String>,
    counts: Option<(usize, usize)>,
    binary: bool,
    masked: bool,
    omitted: Option<Why>,
}

impl Made {
    fn omitted(why: Why) -> Self {
        Self {
            omitted: Some(why),
            ..Self::default()
        }
    }
}

/// The mode git gives the file; `None` when nothing is there.
fn git_mode(state: &State) -> Option<&'static str> {
    match state {
        State::File { mode, .. } if mode & 0o100 != 0 => Some("100755"),
        State::File { .. } => Some("100644"),
        State::Link { .. } => Some("120000"),
        _ => None,
    }
}

/// A name as git prints it: in quotes when it holds a character that would end or bend the line.
fn quoted(name: &[u8]) -> String {
    let plain = |c: char| !c.is_control() && c != '"' && c != '\\';
    if let Some(text) = std::str::from_utf8(name)
        .ok()
        .filter(|text| text.chars().all(plain))
    {
        return text.to_string();
    }
    let mut text = String::from("\"");
    for byte in name {
        match byte {
            b'"' => text.push_str("\\\""),
            b'\\' => text.push_str("\\\\"),
            b'\n' => text.push_str("\\n"),
            b'\t' => text.push_str("\\t"),
            b'\r' => text.push_str("\\r"),
            b' '..=b'~' => text.push(char::from(*byte)),
            other => text.push_str(&format!("\\{other:03o}")),
        }
    }
    text.push('"');
    text
}

/// The name on a `---` or `+++` line: a tab ends one that holds a space.
fn on_line(name: &str) -> String {
    if name.contains(' ') && !name.starts_with('"') {
        format!("{name}\t")
    } else {
        name.to_string()
    }
}

fn longer(what: &str, limit: usize) -> Why {
    let why = format!("{what} longer than {} KiB", limit.div_ceil(1024));
    Why::new(RecordReason::TooLarge, why)
}

impl Maker<'_> {
    fn late(&self) -> bool {
        #[cfg(test)]
        let most = super::hooks::ALL_TIME.get().unwrap_or(ALL_TIME);
        #[cfg(not(test))]
        let most = ALL_TIME;
        self.began.elapsed() > most
    }

    /// Whether a file is as the session left it. `known`: how it looked when that was read last.
    fn is_there_still(&self, chain: &Chain, known: Option<Seen>) -> bool {
        let path = paths::from_stored(&chain.path);
        if known.is_some() && Spot::at_path(&path).kind().ok().map(|(_, seen)| seen) == known {
            return true;
        }
        if self.late() {
            return false;
        }
        super::hooks::at("compared", &path);
        let (now, seen) = look(&path, self.limits, self.objects, Keep::No);
        is_still(&now, seen, &chain.last)
    }

    /// What a file held; the error says why it is not compared.
    fn side(&self, state: &State) -> Result<Side, Why> {
        if let Some(why) = state.uncopied() {
            return Err(why.clone());
        }
        let bytes = match state {
            State::File {
                id: ContentId::Sha(name),
                size,
                ..
            } => {
                if *size > (self.limits.diff_file_bytes as u64).saturating_mul(COMPARED) {
                    return Err(Why::known(
                        RecordReason::TooLarge,
                        "it is too large to be compared",
                    ));
                }
                self.objects.get(name)?
            }
            State::Link { target, .. } => target.clone(),
            _ => return Ok(Side::Absent),
        };
        if bytes.contains(&0) {
            return Ok(Side::Binary);
        }
        Ok(match String::from_utf8(bytes) {
            Ok(text) => Side::Text(text),
            Err(_) => Side::Binary,
        })
    }

    fn file(&mut self, pair: &Pair) -> ChangedFile {
        let (folder, path) = place(&pair.chain.path, self.folders);
        let made = self.diff(pair);
        let chain = &pair.chain;
        ChangedFile {
            folder,
            path,
            status: chain.status(),
            certainty: chain.certainty.clone(),
            attribution: chain.attribution(),
            mixed: chain.broken,
            changed_since: pair.changed_since,
            binary: made.binary,
            added: made.counts.map(|(added, _)| added),
            removed: made.counts.map(|(_, removed)| removed),
            diff: made.text,
            masked: made.masked,
            omitted: made.omitted,
            checkpoints: chain.checkpoints.iter().copied().collect(),
        }
    }

    fn diff(&mut self, pair: &Pair) -> Made {
        if self.late() {
            return Made::omitted(Why::known(
                RecordReason::TooSlow,
                "comparing the changed files took too long",
            ));
        }
        let mut made = self.compare(pair);
        if !self.texts {
            made.text = None;
            return made;
        }
        if let (Some(text), Some(masker)) = (&mut made.text, &self.masker) {
            let shown = masker.mask(text);
            if shown != *text {
                *text = shown;
                made.masked = true;
                made.omitted = Some(Why::known(
                    RecordReason::Secret,
                    "a secret in it is masked: the diff cannot be applied",
                ));
            }
        }
        if let Some(text) = &made.text {
            let why = if text.len() > self.limits.diff_file_bytes {
                Some(("its diff is", self.limits.diff_file_bytes))
            } else if self.bytes + text.len() > self.limits.diff_bytes {
                Some(("the diffs of all files are", self.limits.diff_bytes))
            } else {
                self.bytes += text.len();
                None
            };
            if let Some((what, limit)) = why {
                made.text = None;
                made.masked = false;
                made.omitted = Some(longer(what, limit));
            }
        }
        made
    }

    fn compare(&self, pair: &Pair) -> Made {
        let (before, after) = (pair.before(), pair.after());
        let path = &pair.chain.path;
        if paths::holds_credentials(path) {
            return Made::omitted(paths::CREDENTIALS);
        }
        let name = paths::folder_of(path, self.folders)
            .and_then(|folder| paths::relative(path, folder))
            .unwrap_or(path);
        // Nothing to compare: the same bytes, whether they are kept or not.
        let same = match (before, after) {
            (State::File { id, .. }, State::File { id: other, .. }) => id == other,
            _ => false,
        };
        let (a, b) = if same {
            (Side::Text(String::new()), Side::Text(String::new()))
        } else {
            match (self.side(before), self.side(after)) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(why), _) | (_, Err(why)) => return Made::omitted(why),
            }
        };
        let is_link = |state: &State| matches!(state, State::Link { .. });
        let there = |state: &State| git_mode(state).is_some();
        if there(before) && there(after) && is_link(before) != is_link(after) {
            // git takes a file that became a link for one deleted and one created
            let gone = section(
                name,
                (git_mode(before), None),
                &a,
                &Side::Absent,
                self.limits.diff_file_bytes,
            );
            let came = section(
                name,
                (None, git_mode(after)),
                &Side::Absent,
                &b,
                self.limits.diff_file_bytes,
            );
            return Made {
                counts: gone
                    .counts
                    .zip(came.counts)
                    .map(|((a, b), (c, d))| (a + c, b + d)),
                binary: gone.binary || came.binary,
                omitted: gone.omitted.or(came.omitted),
                text: gone.text.zip(came.text).map(|(gone, came)| gone + &came),
                ..Made::default()
            };
        }
        let modes = (git_mode(before), git_mode(after));
        section(name, modes, &a, &b, self.limits.diff_file_bytes)
    }
}

/// The diff of one file: header lines and hunks. No text when git would print nothing.
fn section(
    name: &[u8],
    modes: (Option<&str>, Option<&str>),
    a: &Side,
    b: &Side,
    limit: usize,
) -> Made {
    let old_name = quoted(&[b"a/", name].concat());
    let new_name = quoted(&[b"b/", name].concat());
    let mut head = String::new();
    match modes {
        (None, Some(mode)) => head.push_str(&format!("new file mode {mode}\n")),
        (Some(mode), None) => head.push_str(&format!("deleted file mode {mode}\n")),
        (Some(was), Some(is)) if was != is => {
            head.push_str(&format!("old mode {was}\nnew mode {is}\n"));
        }
        _ => {}
    }
    let from = if modes.0.is_some() {
        &*old_name
    } else {
        "/dev/null"
    };
    let to = if modes.1.is_some() {
        &*new_name
    } else {
        "/dev/null"
    };
    let mut body = String::new();
    let mut counts = None;
    let binary = matches!(a, Side::Binary) || matches!(b, Side::Binary);
    if binary {
        body = format!("Binary files {from} and {to} differ\n");
    } else {
        let text = |side: &Side| match side {
            Side::Text(text) => text.clone(),
            _ => String::new(),
        };
        let diff = ish_caps::change_preview::line_diff(&text(a), &text(b), limit);
        counts = Some((diff.added, diff.removed));
        let Some(hunks) = diff.hunks else {
            return Made {
                counts,
                ..Made::omitted(longer("its diff is", limit))
            };
        };
        if !hunks.is_empty() {
            body = format!("--- {}\n+++ {}\n{hunks}", on_line(from), on_line(to));
        }
    }
    let text = (!head.is_empty() || !body.is_empty())
        .then(|| format!("diff --git {old_name} {new_name}\n{head}{body}"));
    Made {
        text,
        counts,
        binary,
        ..Made::default()
    }
}

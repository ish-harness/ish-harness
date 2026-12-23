//! The files a session changed, with their diffs.
//!
//! A file is compared as it was before the session's first change of it and as the session left it
//! with its last one: a file that ends as it began is not listed. The diffs read as git prints
//! them, so `git apply` takes them (but for one of a binary file, which only says that it differs).

use super::objects::Objects;
use super::restore::{chains, place, Chain};
use super::scan::is_still;
use super::scan::{look, Keep};
use super::tracker::ChangeTracker;
use super::{paths, Certainty, ContentId, Limits, State};
use ish_data_plane::masking::SecretMasker;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

/// Lines around a change.
const CONTEXT: usize = 3;
/// How long the comparison of one file, and of all files together, may take.
const FILE_TIME: Duration = Duration::from_millis(500);
const ALL_TIME: Duration = Duration::from_secs(5);
/// A file this many times longer than the diff text allowed for it is not compared.
const COMPARED: u64 = 16;
/// The most pairs of a deleted and a created file that are compared to find a renamed one.
const MOST_PAIRS: usize = 2_500;
/// The texts read to find renamed files take no more than this many times the diff text of one
/// file: 64 MiB.
const RENAME_TEXTS: usize = 256;
/// The share of lines, in percent, a renamed file keeps at least.
const ALIKE: usize = 50;

#[cfg(test)]
thread_local! {
    /// The bytes read to find renamed files.
    pub(crate) static TEXTS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What became of a file from its first change to its last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Created,
    Modified,
    Deleted,
    Renamed,
}

/// One file a session changed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangedFile {
    /// The session's folder that holds it; `None` outside all of them.
    pub folder: Option<String>,
    /// Its path in the folder, with `/`; the whole path outside.
    pub path: String,
    /// Of a renamed file: its earlier path.
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub certainty: Certainty,
    /// Something else changed the file between two changes of the session: the diff holds that too.
    pub mixed: bool,
    /// The file is not as the session left it any more.
    pub changed_since: bool,
    pub binary: bool,
    /// Lines added and removed; `None` without a diff.
    pub added: Option<usize>,
    pub removed: Option<usize>,
    /// A diff as git prints it.
    pub diff: Option<String>,
    /// The diff holds `[SECRET:...]` in place of a secret: it cannot be applied.
    pub masked: bool,
    /// Why there is no diff text, or not all of it.
    pub omitted: Option<String>,
    /// The checkpoints whose turns changed it.
    pub checkpoints: Vec<i64>,
}

/// The files a session changed.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SessionChanges {
    pub files: Vec<ChangedFile>,
    /// Commands whose changes are not known, with the reason.
    pub unknown: Vec<String>,
    /// Folders in which something a command changed is not recorded, one entry each, with the
    /// reason: they are not watched, or git ignores some of their files.
    pub not_recorded: Vec<(String, String)>,
}

/// A file the session changed, before its diff is made.
struct Pair {
    /// The chain of the file, and of a renamed file's earlier path.
    new: Chain,
    old: Option<Chain>,
    changed_since: bool,
}

impl Pair {
    fn before(&self) -> &State {
        self.old.as_ref().map_or(&self.new.first, |old| &old.first)
    }

    fn after(&self) -> &State {
        &self.new.last
    }
}

impl ChangeTracker {
    /// The files the session changed since `since` (a checkpoint; `None`: since it began), by
    /// path.
    pub fn changes(&self, since: Option<i64>) -> Result<SessionChanges, String> {
        let inner = &self.inner;
        let since = since.unwrap_or(0);
        let (pairs, folders, unknown, not_recorded) = {
            let mut live = inner.lock()?;
            inner.catch_up(&mut live)?;
            if since != 0
                && !live
                    .journal
                    .checkpoints()?
                    .iter()
                    .any(|row| row.seq == since)
            {
                return Err(format!("the session has no checkpoint {since}"));
            }
            let mut pairs = Vec::new();
            for chain in chains(live.journal.changes(since)?) {
                if chain.first.same(&chain.last) {
                    continue;
                }
                // while no call of the session can change it
                let path = paths::from_stored(&chain.path);
                let (now, seen) = look(&path, &inner.limits, &inner.objects, Keep::No);
                pairs.push(Pair {
                    changed_since: !is_still(&now, seen, &chain.last),
                    new: chain,
                    old: None,
                });
            }
            let mut unknown = BTreeSet::new();
            let mut not_recorded = BTreeMap::new();
            for command in live.journal.commands(since, false)? {
                unknown.extend(command.unknown);
                let heads: BTreeMap<String, serde_json::Value> =
                    serde_json::from_str(&command.heads).unwrap_or_default();
                for (path, why) in command.unwatched {
                    not_recorded.insert(paths::shown(&path), why);
                }
                for folder in heads.into_keys() {
                    not_recorded.entry(folder).or_insert_with(|| {
                        "commands are not watched in the files git ignores".into()
                    });
                }
            }
            (
                pairs,
                live.stored_folders.clone(),
                unknown,
                not_recorded.into_iter().collect(),
            )
        };
        let mut maker = Maker {
            objects: &inner.objects,
            limits: &inner.limits,
            folders: &folders,
            masker: inner.objects.text_masker(),
            began: Instant::now(),
            bytes: 0,
        };
        let mut pairs = maker.renames(pairs);
        pairs.sort_by_cached_key(|pair| place(&pair.new.path, &folders));
        Ok(SessionChanges {
            files: pairs.iter().map(|pair| maker.file(pair)).collect(),
            unknown: unknown.into_iter().collect(),
            not_recorded,
        })
    }
}

impl SessionChanges {
    /// The diffs of all files, one after another. When the files lie in several folders, a line
    /// names the folder before its files: the paths of a diff start at the folder.
    pub fn combined_diff(&self) -> String {
        let folders: BTreeSet<_> = self.files.iter().map(|file| &file.folder).collect();
        let mut text = String::new();
        let mut last = None;
        for file in &self.files {
            let Some(diff) = &file.diff else {
                continue;
            };
            if folders.len() > 1 && last != Some(&file.folder) {
                // on one line, whatever the folder is called
                let folder = file.folder.as_deref().unwrap_or("(outside)");
                text.push_str(&format!("# folder: {}\n", quoted(folder.as_bytes())));
                last = Some(&file.folder);
            }
            text.push_str(diff);
        }
        text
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
    masker: Option<SecretMasker>,
    began: Instant,
    /// The diff text made so far.
    bytes: usize,
}

/// A diff of one file: its text, and what is said beside it.
#[derive(Default)]
struct Made {
    text: Option<String>,
    counts: Option<(usize, usize)>,
    binary: bool,
    masked: bool,
    omitted: Option<String>,
}

impl Made {
    fn omitted(why: impl Into<String>) -> Self {
        Self {
            omitted: Some(why.into()),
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

/// The lines of a text, as git counts them: each ends at `\n` only.
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// How many lines, in percent, two texts have in common.
fn likeness(a: &str, b: &str) -> usize {
    let (a, b) = (lines(a), lines(b));
    let most = a.len().max(b.len());
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for line in &a {
        *counts.entry(line).or_default() += 1;
    }
    let mut shared = 0usize;
    for line in &b {
        if let Some(left) = counts.get_mut(line).filter(|left| **left > 0) {
            *left -= 1;
            shared += 1;
        }
    }
    (shared * 100).checked_div(most).unwrap_or(0)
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

impl Maker<'_> {
    /// Joins a deleted file and a created one of the same folder that hold the same, or nearly.
    fn renames(&self, mut pairs: Vec<Pair>) -> Vec<Pair> {
        let folder = |pair: &Pair| paths::folder_of(&pair.new.path, self.folders);
        let deleted = |pair: &Pair| {
            git_mode(&pair.new.first).is_some() && matches!(pair.new.last, State::Absent)
        };
        let created = |pair: &Pair| {
            matches!(pair.new.first, State::Absent) && git_mode(&pair.new.last).is_some()
        };
        let mut gone: Vec<usize> = (0..pairs.len()).filter(|at| deleted(&pairs[*at])).collect();
        let mut made: Vec<usize> = (0..pairs.len()).filter(|at| created(&pairs[*at])).collect();
        // (deleted, created)
        let mut joined: Vec<(usize, usize)> = Vec::new();

        // the same bytes; the same file name first
        let mut by_content: HashMap<(Option<&Vec<u8>>, &str), Vec<usize>> = HashMap::new();
        for at in &gone {
            if let State::File {
                id: ContentId::Sha(name),
                size: 1..,
                ..
            } = &pairs[*at].new.first
            {
                by_content
                    .entry((folder(&pairs[*at]), name))
                    .or_default()
                    .push(*at);
            }
        }
        made.retain(|at| {
            let State::File {
                id: ContentId::Sha(name),
                ..
            } = &pairs[*at].new.last
            else {
                return true;
            };
            let Some(from) = by_content.get_mut(&(folder(&pairs[*at]), name.as_str())) else {
                return true;
            };
            let last_part = |at: usize| {
                let path = &pairs[at].new.path;
                path.rsplit(|byte| *byte == b'/').next().map(<[u8]>::to_vec)
            };
            let wanted = last_part(*at);
            let nth = from.iter().position(|from| last_part(*from) == wanted);
            if from.is_empty() {
                return true;
            }
            joined.push((from.remove(nth.unwrap_or(0)), *at));
            false
        });
        gone.retain(|at| !joined.iter().any(|(from, _)| from == at));

        // most lines the same
        if gone.len().saturating_mul(made.len()) <= MOST_PAIRS {
            // without all of them a renamed file is listed as a deleted and a created one
            let mut room = self.limits.diff_file_bytes.saturating_mul(RENAME_TEXTS) as u64;
            let mut texts = |list: &[usize], first: bool| -> BTreeMap<usize, String> {
                let mut texts = BTreeMap::new();
                for at in list {
                    let chain = &pairs[*at].new;
                    let state = if first { &chain.first } else { &chain.last };
                    let State::File { size, .. } = state else {
                        continue;
                    };
                    if self.late() || *size > room {
                        break;
                    }
                    if let Ok(Side::Text(text)) = self.side(state) {
                        room -= *size;
                        #[cfg(test)]
                        TEXTS_READ.set(TEXTS_READ.get() + *size);
                        texts.insert(*at, text);
                    }
                }
                texts
            };
            let (from, to) = (texts(&gone, true), texts(&made, false));
            let mut alike = Vec::new();
            for (a, before) in &from {
                for (b, after) in &to {
                    if folder(&pairs[*a]) != folder(&pairs[*b]) || self.late() {
                        continue;
                    }
                    let percent = likeness(before, after);
                    if percent >= ALIKE {
                        alike.push((percent, *a, *b));
                    }
                }
            }
            alike.sort_by_key(|(percent, a, b)| (std::cmp::Reverse(*percent), *a, *b));
            for (_, a, b) in alike {
                if !joined.iter().any(|(from, to)| *from == a || *to == b) {
                    joined.push((a, b));
                }
            }
        }

        let mut slots: Vec<Option<Pair>> = pairs.drain(..).map(Some).collect();
        for (from, to) in joined {
            if let (Some(from), Some(to)) = (slots[from].take(), slots[to].as_mut()) {
                to.changed_since |= from.changed_since;
                to.old = Some(from.new);
            }
        }
        slots.into_iter().flatten().collect()
    }

    fn late(&self) -> bool {
        self.began.elapsed() > ALL_TIME
    }

    /// What a file held; the error says why it is not compared.
    fn side(&self, state: &State) -> Result<Side, String> {
        if let Some(why) = state.uncopied() {
            return Err(why.to_string());
        }
        let bytes = match state {
            State::File {
                id: ContentId::Sha(name),
                size,
                ..
            } => {
                if *size > (self.limits.diff_file_bytes as u64).saturating_mul(COMPARED) {
                    return Err("it is too large to be compared".into());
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
        let (folder, path) = place(&pair.new.path, self.folders);
        let made = self.diff(pair);
        let chains = || std::iter::once(&pair.new).chain(&pair.old);
        let status = match (&pair.old, pair.before(), pair.after()) {
            (Some(_), _, _) => FileStatus::Renamed,
            (_, _, State::Absent) => FileStatus::Deleted,
            (_, State::Absent | State::Unknown(_), _) => FileStatus::Created,
            _ => FileStatus::Modified,
        };
        // the less certain of the two halves of a rename
        let certainty = chains()
            .map(|chain| &chain.certainty)
            .max_by_key(|certainty| match certainty {
                Certainty::Certain => 0,
                Certainty::DuringCommand => 1,
                Certainty::Unclear { .. } => 2,
            })
            .cloned()
            .unwrap_or(Certainty::Certain);
        let checkpoints: BTreeSet<i64> = chains()
            .flat_map(|chain| chain.checkpoints.iter().copied())
            .collect();
        ChangedFile {
            folder,
            path,
            old_path: pair
                .old
                .as_ref()
                .map(|old| place(&old.path, self.folders).1),
            status,
            certainty,
            mixed: chains().any(|chain| chain.broken),
            changed_since: pair.changed_since,
            binary: made.binary,
            added: made.counts.map(|(added, _)| added),
            removed: made.counts.map(|(_, removed)| removed),
            diff: made.text,
            masked: made.masked,
            omitted: made.omitted,
            checkpoints: checkpoints.into_iter().collect(),
        }
    }

    fn diff(&mut self, pair: &Pair) -> Made {
        if self.late() {
            return Made::omitted("comparing the changed files took too long");
        }
        let mut made = self.compare(pair);
        if let (Some(text), Some(masker)) = (&mut made.text, &self.masker) {
            let shown = masker.mask(text);
            if shown != *text {
                *text = shown;
                made.masked = true;
                made.omitted = Some("a secret in it is masked: the diff cannot be applied".into());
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
                made.omitted = Some(format!("{what} longer than {} KiB", limit.div_ceil(1024)));
            }
        }
        made
    }

    fn compare(&self, pair: &Pair) -> Made {
        let (before, after) = (pair.before(), pair.after());
        let mut chains = std::iter::once(&pair.new).chain(&pair.old);
        if chains.any(|chain| paths::holds_credentials(&chain.path)) {
            return Made::omitted(paths::CREDENTIALS);
        }
        let name = |chain: &Chain| -> Vec<u8> {
            paths::folder_of(&chain.path, self.folders)
                .and_then(|folder| paths::relative(&chain.path, folder))
                .unwrap_or(&chain.path)
                .to_vec()
        };
        let new = name(&pair.new);
        let old = pair.old.as_ref().map_or_else(|| new.clone(), name);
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
                &old,
                &old,
                (git_mode(before), None),
                None,
                &a,
                &Side::Absent,
            );
            let came = section(&new, &new, (None, git_mode(after)), None, &Side::Absent, &b);
            return Made {
                counts: gone
                    .counts
                    .zip(came.counts)
                    .map(|((a, b), (c, d))| (a + c, b + d)),
                binary: gone.binary || came.binary,
                text: gone.text.zip(came.text).map(|(gone, came)| gone + &came),
                ..Made::default()
            };
        }
        let alike = pair.old.as_ref().map(|_| match (&a, &b) {
            _ if same => 100,
            // never 100: that would say that nothing else changed
            (Side::Text(a), Side::Text(b)) => likeness(a, b).min(99),
            _ => 0,
        });
        let modes = (git_mode(before), git_mode(after));
        let mut made = section(&old, &new, modes, alike, &a, &b);
        if made.text.is_none() && made.omitted.is_none() {
            if let (State::File { mode, .. }, State::File { mode: now, .. }) = (before, after) {
                made.omitted = Some(format!(
                    "only its permissions changed, from {mode:03o} to {now:03o}"
                ));
            }
        }
        made
    }
}

/// The diff of one file: header lines and hunks. No text when git would print nothing.
fn section(
    old: &[u8],
    new: &[u8],
    modes: (Option<&str>, Option<&str>),
    alike: Option<usize>,
    a: &Side,
    b: &Side,
) -> Made {
    let old_name = quoted(&[b"a/", old].concat());
    let new_name = quoted(&[b"b/", new].concat());
    let mut head = String::new();
    match modes {
        (None, Some(mode)) => head.push_str(&format!("new file mode {mode}\n")),
        (Some(mode), None) => head.push_str(&format!("deleted file mode {mode}\n")),
        (Some(was), Some(is)) if was != is => {
            head.push_str(&format!("old mode {was}\nnew mode {is}\n"));
        }
        _ => {}
    }
    if let Some(percent) = alike {
        head.push_str(&format!(
            "similarity index {percent}%\nrename from {}\nrename to {}\n",
            quoted(old),
            quoted(new)
        ));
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
        let (hunks, added, removed) = hunks(&text(a), &text(b));
        counts = Some((added, removed));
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

/// The hunks between two texts, and how many lines they add and remove.
fn hunks(a: &str, b: &str) -> (String, usize, usize) {
    use similar::ChangeTag;
    let (a, b) = (lines(a), lines(b));
    let diff = similar::TextDiff::configure()
        .timeout(FILE_TIME)
        .diff_slices(&a, &b);
    let (mut text, mut added, mut removed) = (String::new(), 0, 0);
    for group in diff.grouped_ops(CONTEXT) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        // an empty range is named by the line before it
        let range = |start: usize, end: usize| match end - start {
            0 => format!("{start},0"),
            1 => format!("{}", start + 1),
            length => format!("{},{length}", start + 1),
        };
        text.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(first.old_range().start, last.old_range().end),
            range(first.new_range().start, last.new_range().end)
        ));
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
            text.push(match change.tag() {
                ChangeTag::Equal => ' ',
                ChangeTag::Delete => {
                    removed += 1;
                    '-'
                }
                ChangeTag::Insert => {
                    added += 1;
                    '+'
                }
            });
            let line: &str = change.value();
            text.push_str(line);
            if !line.ends_with('\n') {
                text.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    (text, added, removed)
}

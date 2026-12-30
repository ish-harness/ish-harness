//! Going back to a checkpoint: what would happen to each file, and doing it.

use super::diff::FileStatus;
use super::journal::{
    now_ms, unwritable, Change, CheckpointRow, CheckpointWrite, Journal, NewCheckpoint,
    OpenRestore, RestoreMark,
};
use super::objects::{Objects, NOT_KEPT};
use super::reasons::{Fault, Why};
use super::scan::{look, look_in, Keep, A_FOLDER, TOO_SLOW};
use super::spot::{Folder, Spot};
use super::tracker::{no_checkpoint, ChangeTracker, Inner, Live};
use super::{flush, git, hooks, paths, Certainty, ContentId, Limits, Source, State};
use ish_caps::file_tools::Given;
use ish_data_plane::events::{Attribution, RecordReason, RestoreScope};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What starts the name of a file a restore writes beside the one it replaces: this, 32 hex
/// digits, and `.new` or `.old`.
pub(crate) const TEMP_PREFIX: &str = ".ish-restore-";

/// Which files go back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Only these files (absolute paths). A file named here goes back even when it changed or
    /// was created during a command, or while a background job ran. `None`: every file.
    pub paths: Option<Vec<PathBuf>>,
    /// Files that were there before and changed during a command of the session go back too.
    /// Without it only what the session's file tools did does. A file that is new since a
    /// command is left in place unless it is named in `paths`.
    pub include_command_changes: bool,
}

/// What a restore does to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Its earlier content and mode replace what is there.
    Rewrite,
    /// It is made again.
    Recreate,
    /// It is removed: it was not there.
    Remove,
    /// Nothing: it already is as it was.
    Keep,
}

/// Whether a file goes back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Restore,
    /// It is not sure that the session made the change, and the selection does not include it.
    Leave {
        reason: String,
    },
    /// The file no longer is as the session left it, or something else changed it in between:
    /// going back would lose that.
    Conflict {
        reason: String,
    },
    /// What it was is not known, or what is there now cannot be kept.
    Unavailable {
        reason: Why,
    },
    /// Something stands in the way that can be put right.
    Blocked {
        reason: Why,
    },
}

/// One file of a [`Plan`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedFile {
    /// The session's folder that holds it; `None` outside all of them.
    pub folder: Option<String>,
    /// Its path in the folder, with `/`; the whole path outside.
    pub path: String,
    pub action: Action,
    pub certainty: Certainty,
    #[serde(flatten)]
    pub decision: Decision,
}

/// What going back to a checkpoint would do.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Plan {
    /// The files that changed since the checkpoint, by path.
    pub files: Vec<PlannedFile>,
    /// What going back does not cover: commits, the index, commands whose changes are unknown.
    pub notes: Vec<String>,
}

/// What became of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Restored,
    Removed,
    NotRestored {
        #[serde(flatten)]
        why: Decision,
    },
}

/// One file of a [`Report`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RestoredFile {
    pub folder: Option<String>,
    pub path: String,
    #[serde(flatten)]
    pub outcome: Outcome,
    /// How sure it is that the session made the changes that were, or would be, undone.
    pub certainty: Certainty,
    /// It was as it was at the checkpoint before this restore, which did nothing to it.
    pub already: bool,
    /// It is not there now.
    pub absent: bool,
}

/// What a restore did.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    pub files: Vec<RestoredFile>,
    /// The folders the session had made that are empty and gone now.
    pub removed_folders: Vec<String>,
    pub notes: Vec<String>,
    /// The checkpoint that undoes this restore; `None` when there was nothing to do.
    pub checkpoint: Option<i64>,
    /// A repository's HEAD is not where it was at the checkpoint.
    pub head_moved: bool,
}

/// A restore that was cut short and does not go on, because another one or a turn follows it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GivenUp {
    /// Its own checkpoint, which undoes what it did.
    pub(crate) seq: i64,
    /// The checkpoint it went back to.
    pub(crate) to: i64,
    pub(crate) scope: RestoreScope,
    /// What it did before it was cut short.
    pub(crate) restored: Vec<String>,
    pub(crate) deleted: Vec<String>,
    /// The files it did not get to: they are as they were.
    pub(crate) left: Vec<String>,
    pub(crate) head_moved: bool,
    pub(crate) notes: Vec<String>,
}

/// What a restore of files is part of, and how its checkpoint is written.
pub(crate) struct Restoring<'a> {
    pub(crate) scope: RestoreScope,
    /// Writes down that earlier restores are given up, before anything else.
    pub(crate) end: &'a mut dyn FnMut(Vec<GivenUp>, Vec<CheckpointWrite>) -> Result<(), Fault>,
    /// Writes the checkpoint of the restore, before the first file changes. After an error none
    /// does.
    pub(crate) add: &'a mut dyn FnMut(NewCheckpoint) -> Result<(), Fault>,
}

/// What [`ChangeTracker::restore_files`] did.
pub(crate) struct Restored {
    pub(crate) report: Report,
    /// To be written now: the restore is over.
    pub(crate) writes: Vec<CheckpointWrite>,
}

/// All changes of one file from a checkpoint on.
pub(super) struct Chain {
    pub(super) path: Vec<u8>,
    pub(super) first: State,
    pub(super) last: State,
    pub(super) certainty: Certainty,
    /// Something else changed the file between two of the session's changes, or may have.
    pub(super) broken: bool,
    /// Which changes there are: by the session's calls, and by it is unclear whom.
    calls: bool,
    unclear: bool,
    /// Someone else may have made one of them.
    others: bool,
    /// Another session may have made one of them.
    pub(super) shared: Option<String>,
    pub(super) checkpoints: BTreeSet<i64>,
    folders: BTreeSet<Vec<u8>>,
    /// When the call of the first change started.
    first_ms: i64,
    last_ms: i64,
}

/// The changes by file, sorted by path. Changes that are not finished are left out.
pub(super) fn chains(changes: Vec<Change>) -> Vec<Chain> {
    let mut chains: BTreeMap<Vec<u8>, Chain> = BTreeMap::new();
    for change in changes {
        let Some(after) = change.after else {
            continue;
        };
        let certainty = match (&change.before, change.source) {
            (State::Unknown(reason), _) => Certainty::Unclear {
                reason: reason.to_string(),
            },
            (_, Source::FileTool | Source::Restore) => Certainty::Certain,
            (_, Source::Command) => Certainty::DuringCommand,
            (
                _,
                Source::BackgroundJob
                | Source::Overlap
                | Source::Interrupted
                | Source::OtherSession,
            ) => Certainty::Unclear {
                reason: change.note.clone().unwrap_or_default(),
            },
        };
        let shared = change
            .note
            .filter(|_| change.source == Source::OtherSession);
        let chain = chains.entry(change.path.clone()).or_insert_with(|| Chain {
            path: change.path,
            first: change.before.clone(),
            last: change.before.clone(),
            certainty: Certainty::Certain,
            broken: false,
            calls: false,
            unclear: false,
            others: false,
            shared: None,
            checkpoints: BTreeSet::new(),
            folders: BTreeSet::new(),
            first_ms: change.started_ms,
            last_ms: 0,
        });
        // the first change starts the chain with its own `before`
        if !chain.checkpoints.is_empty() && !chain.last.same(&change.before) {
            chain.broken = true;
        }
        // Going back over both would undo what may be the user's edit.
        chain.unclear |= matches!(certainty, Certainty::Unclear { .. });
        chain.calls |= matches!(change.source, Source::FileTool | Source::Command);
        chain.broken |= chain.unclear && chain.calls;
        chain.others |= matches!(
            change.source,
            Source::Overlap | Source::Interrupted | Source::OtherSession
        );
        chain.last = after;
        chain.last_ms = change.started_ms;
        chain.checkpoints.insert(change.checkpoint);
        chain.folders.extend(change.folders);
        chain.shared = chain.shared.take().or(shared);
        let rank = |certainty: &Certainty| match certainty {
            Certainty::Certain => 0,
            Certainty::DuringCommand => 1,
            Certainty::Unclear { .. } => 2,
        };
        if rank(&certainty) > rank(&chain.certainty) {
            chain.certainty = certainty;
        }
    }
    chains.into_values().collect()
}

impl Chain {
    pub(super) fn status(&self) -> FileStatus {
        match (&self.first, &self.last) {
            (_, State::Absent) => FileStatus::Deleted,
            (State::Absent | State::Unknown(_), _) => FileStatus::Created,
            _ => FileStatus::Modified,
        }
    }

    pub(super) fn attribution(&self) -> Attribution {
        if self.broken || self.others {
            Attribution::Mixed
        } else if self.certainty == Certainty::Certain {
            Attribution::Tool
        } else {
            Attribution::Command
        }
    }
}

/// The folder of a file, and its path in it, as they are shown.
pub(super) fn place(path: &[u8], folders: &[Vec<u8>]) -> (Option<String>, String) {
    match paths::folder_of(path, folders) {
        Some(folder) => (
            Some(paths::shown(folder)),
            paths::shown_below(paths::relative(path, folder).unwrap_or(path)),
        ),
        None => (None, paths::shown(path)),
    }
}

/// What stands in the way of a file.
struct Obstacle {
    at: PathBuf,
    reason: Why,
}

/// What would have to be removed before anything can be written at `path`, if so. `folder` is the
/// session's folder that holds it.
fn blocked(path: &Path, folder: &Path) -> Option<Obstacle> {
    let obstacle = |at: &Path, word: RecordReason, reason: String| {
        Some(Obstacle {
            at: at.to_path_buf(),
            reason: Why::new(word, reason),
        })
    };
    if !paths::unlinked(folder) {
        return obstacle(
            folder,
            RecordReason::FolderMissing,
            format!("the folder {} is not there", folder.display()),
        );
    }
    let above: Vec<&Path> = path
        .ancestors()
        .skip(1)
        .take_while(|above| *above != folder && above.starts_with(folder))
        .collect();
    for part in above.into_iter().rev() {
        match std::fs::symlink_metadata(part) {
            Ok(found) if !found.is_dir() => {
                return obstacle(
                    part,
                    RecordReason::SpecialFile,
                    format!(
                        "{} is no longer a folder; move it away and try again",
                        part.display()
                    ),
                );
            }
            // a junction
            Ok(_) if !paths::unlinked(part) => {
                let why = format!("{} is a link now", part.display());
                return obstacle(part, RecordReason::SpecialFile, why);
            }
            _ => {}
        }
    }
    if std::fs::symlink_metadata(path).is_ok_and(|found| found.is_dir()) {
        return obstacle(
            path,
            RecordReason::SpecialFile,
            "a folder now stands where this file was; move it away and try again".into(),
        );
    }
    None
}

/// Whether the same restore clears `obstacle` before it writes files: it removes the file that
/// stands there, or every file in the folder that does, and the session made that folder.
fn cleared(obstacle: &Path, removed: &BTreeSet<Vec<u8>>, made: &BTreeSet<Vec<u8>>) -> bool {
    let is_in = |set: &BTreeSet<Vec<u8>>, path: &Path| {
        paths::stored(path).is_some_and(|path| set.contains(&path))
    };
    let mut todo = vec![obstacle.to_path_buf()];
    while let Some(path) = todo.pop() {
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => {
                let Ok(entries) = std::fs::read_dir(&path) else {
                    return false;
                };
                if !is_in(made, &path) {
                    return false;
                }
                todo.extend(entries.flatten().map(|entry| entry.path()));
            }
            _ if is_in(removed, &path) => {}
            _ => return false,
        }
    }
    true
}

/// See [`paths::only_another_spelling`].
fn only_another_spelling(path: &Path) -> bool {
    #[cfg(test)]
    if OTHER_SPELLING.with_borrow(|there| there.as_deref() == Some(path)) {
        return true;
    }
    paths::only_another_spelling(path)
}

/// What was asked for.
struct Chosen<'a> {
    row: &'a CheckpointRow,
    named: bool,
    commands: bool,
}

struct Item {
    chain: Chain,
    folder: Option<Vec<u8>>,
    file: PlannedFile,
}

impl ChangeTracker {
    /// What [`Self::restore`] would do now. Nothing is changed.
    pub fn preview(&self, checkpoint: i64, selection: &Selection) -> Result<Plan, Fault> {
        let mut live = self.inner.lock()?;
        self.inner.catch_up(&mut live)?;
        let items = self.inner.plan(&live, checkpoint, selection)?;
        Ok(Plan {
            files: items.into_iter().map(|item| item.file).collect(),
            notes: notes(&live, checkpoint)?.0,
        })
    }

    /// Takes the files back to how they were at `checkpoint`, before its prompt ran (of a
    /// restore's checkpoint: before that restore). Each file is decided anew when its turn comes
    /// and goes back whole or stays as it is.
    ///
    /// A restore that was cut short goes on when it is asked for again, under the checkpoint it
    /// had made. Any other restore, and the next turn, gives it up. An error means that no file
    /// was changed; what fails once files were is in the report's notes.
    pub(crate) fn restore_files(
        &self,
        checkpoint: i64,
        selection: &Selection,
        restoring: &mut Restoring<'_>,
    ) -> Result<Restored, Fault> {
        let mut live = self.inner.lock()?;
        if live.command_runs() {
            return Err(Fault::Conflict("a command of this session is running"));
        }
        self.inner.catch_up(&mut live)?;
        let mut items = self.inner.plan(&live, checkpoint, selection)?;
        let (notes, head_moved) = notes(&live, checkpoint)?;
        let mut report = Report {
            notes,
            head_moved,
            ..Report::default()
        };
        let mut open = live.journal.open_restores()?;
        open.retain(|restore| restore.mark.to == checkpoint);
        let half = open.pop();
        let half_seq = half.as_ref().map(|half| half.seq);
        let ended = give_up(&live, half_seq, Some(checkpoint))?;
        for path in ended.given_up.iter().flat_map(|restore| &restore.left) {
            report.notes.push(format!(
                "an earlier restore was interrupted before it got to {path}: the file is left as it is"
            ));
        }
        if !ended.now.is_empty() {
            (restoring.end)(ended.given_up, ended.now)?;
        }
        let mut writes = ended.with_this;
        // what is removed first makes room for what is made again
        items.sort_by_key(|item| item.file.action != Action::Remove);
        let decided = items.iter().map(|item| item.chain.path.clone()).collect();
        let mark = RestoreMark {
            to: checkpoint,
            scope: restoring.scope,
            include_command_changes: selection.include_command_changes,
            files: Vec::new(),
            conversation: restoring.scope == RestoreScope::Both,
            interrupted: Vec::new(),
        };
        live.journal.flushed(true);
        let done =
            self.inner
                .restore_items(&mut live, (mark, restoring.add), half, items, &mut report);
        live.journal.flushed(false);
        done?;
        hooks::at("decided", Path::new(""));
        // the files are back: a failure from here on goes into the report, not instead of it
        match live.journal.decided(checkpoint, &decided) {
            Ok(ended) => writes.extend(ended),
            Err(error) => report.notes.push(format!(
                "the files are as this report says, but an earlier restore to this point could not \
                 be written down as ended: {error}"
            )),
        }
        report
            .files
            .sort_by(|a, b| (&a.folder, &a.path).cmp(&(&b.folder, &b.path)));
        Ok(Restored { report, writes })
    }

    /// The checkpoint of a restore that changes no file, for the caller to write.
    pub(crate) fn next_restore(
        &self,
        checkpoint: i64,
        scope: RestoreScope,
    ) -> Result<NewCheckpoint, Fault> {
        let live = self.inner.lock()?;
        let mark = RestoreMark {
            to: checkpoint,
            scope,
            include_command_changes: false,
            files: Vec::new(),
            conversation: false,
            interrupted: Vec::new(),
        };
        let seq = live.next_checkpoint()?;
        Ok(NewCheckpoint::new(seq, live.files_mark(), Some(mark)))
    }
}

/// See [`give_up`].
pub(super) struct Ended {
    pub(super) given_up: Vec<GivenUp>,
    /// What says so in the journal.
    pub(super) now: Vec<CheckpointWrite>,
    /// Of a restore to the same checkpoint that got to every file: it is written down as ended
    /// with the next one, since until then its checkpoint may be the one that undoes that too.
    pub(super) with_this: Vec<CheckpointWrite>,
}

/// The restores that were cut short, but for the one of checkpoint `but`, do not go on. `to`: the
/// checkpoint the restore that follows goes back to.
pub(super) fn give_up(live: &Live, but: Option<i64>, to: Option<i64>) -> Result<Ended, Fault> {
    let (open, writes) = live.journal.end_restores(but)?;
    let mut ended = Ended {
        given_up: Vec::new(),
        now: Vec::new(),
        with_this: Vec::new(),
    };
    for write in writes {
        let CheckpointWrite::Restore { seq, mark } = &write else {
            continue;
        };
        let half = open.iter().find(|restore| restore.seq == *seq);
        if half.is_none() && to == Some(mark.to) {
            ended.with_this.push(write);
            continue;
        }
        let mut done: BTreeMap<Vec<u8>, bool> = BTreeMap::new();
        for change in live.journal.changes(*seq)? {
            if let (true, Source::Restore, Some(after)) =
                (change.checkpoint == *seq, change.source, change.after)
            {
                done.insert(change.path, matches!(after, State::Absent));
            }
        }
        let shown = |path: &Vec<u8>| paths::from_stored(path).display().to_string();
        let which = |absent: bool| {
            let those = done.iter().filter(move |(_, gone)| **gone == absent);
            those.map(|(path, _)| shown(path)).collect()
        };
        let (mut notes, head_moved) = notes(live, mark.to)?;
        if half.is_some_and(|half| half.mark.conversation) {
            notes.push("the restore was cut short before the conversation went back".into());
        }
        ended.given_up.push(GivenUp {
            seq: *seq,
            to: mark.to,
            scope: mark.scope,
            restored: which(false),
            deleted: which(true),
            left: half
                .map_or(&[][..], |half| &half.mark.files)
                .iter()
                .map(shown)
                .collect(),
            head_moved,
            notes,
        });
        ended.now.push(write);
    }
    Ok(ended)
}

/// What going back leaves as it is, and whether a repository's HEAD moved.
fn notes(live: &Live, checkpoint: i64) -> Result<(Vec<String>, bool), Fault> {
    let mut notes = Vec::new();
    let mut moved = false;
    let mut seen = BTreeSet::new();
    let commands = live.journal.commands(checkpoint, false)?;
    let mut first: BTreeMap<String, (String, String)> = BTreeMap::new();
    for command in &commands {
        let heads: BTreeMap<String, (String, String)> =
            serde_json::from_str(&command.heads).unwrap_or_default();
        for (folder, head) in heads {
            first.entry(folder).or_insert(head);
        }
        if let Some(why) = &command.unknown {
            if seen.insert(why.to_string()) {
                notes.push(format!("what a command changed is not known: {why}"));
            }
        }
        for (folder, why) in &command.unwatched {
            let folder = paths::shown(folder);
            if seen.insert(folder.clone()) {
                notes.push(format!(
                    "what commands changed in {folder} is not recorded: {why}"
                ));
            }
        }
    }
    for (folder, (head, index)) in first {
        let Some(repo) = git::repository(Path::new(&folder)) else {
            continue;
        };
        let now = git::head(&repo.top);
        if now != head {
            moved = true;
            notes.push(format!(
                "HEAD of {folder} moved from {head} to {now}: commits and branch changes are not undone"
            ));
        } else if git::staged(&repo).is_ok_and(|(_, now)| now != index) {
            notes.push(format!(
                "what is staged in {folder} changed: the git index is not touched"
            ));
        }
    }
    Ok((notes, moved))
}

impl Inner {
    fn plan(
        &self,
        live: &Live,
        checkpoint: i64,
        selection: &Selection,
    ) -> Result<Vec<Item>, Fault> {
        let rows = live.journal.checkpoints()?;
        let Some(row) = rows.iter().find(|row| row.seq == checkpoint) else {
            return Err(no_checkpoint(checkpoint));
        };
        let named: Option<BTreeSet<Vec<u8>>> = selection.paths.as_ref().map(|named| {
            named
                .iter()
                // as it was named too: a folder above it may have become a link since
                .flat_map(|path| [paths::stored(&paths::settled(path)), paths::stored(path)])
                .flatten()
                .collect()
        });
        let mut items: Vec<Item> = Vec::new();
        for chain in chains(live.journal.changes(checkpoint)?) {
            if named
                .as_ref()
                .is_some_and(|named| !named.contains(&chain.path))
            {
                continue;
            }
            let path = paths::from_stored(&chain.path);
            let (now, _) = look(&path, &self.limits, &self.objects, Keep::No);
            let there = !matches!(now, State::Absent);
            let kept = now.same(&chain.first);
            let chosen = Chosen {
                row,
                named: named.is_some(),
                commands: selection.include_command_changes,
            };
            let decision = self.decide(live, &chain, &now, &chosen, false)?;
            let kept = kept && decision == Decision::Restore;
            let (folder, shown) = place(&chain.path, &live.stored_folders);
            items.push(Item {
                folder: paths::folder_of(&chain.path, &live.stored_folders).cloned(),
                file: PlannedFile {
                    folder,
                    path: shown,
                    action: match (&chain.first, there) {
                        _ if kept => Action::Keep,
                        (State::Absent | State::Unknown(_), _) => Action::Remove,
                        (_, true) => Action::Rewrite,
                        (_, false) => Action::Recreate,
                    },
                    certainty: chain.certainty.clone(),
                    decision,
                },
                chain,
            });
        }
        // What this restore removes stands in no one's way: a file the session replaced by a
        // folder of its own files, or a folder by a file.
        let going = |item: &&Item| {
            item.file.action == Action::Remove && item.file.decision == Decision::Restore
        };
        let removed: BTreeSet<Vec<u8>> = items
            .iter()
            .filter(going)
            .map(|item| item.chain.path.clone())
            .collect();
        let made: BTreeSet<Vec<u8>> = items
            .iter()
            .filter(going)
            .flat_map(|item| item.chain.folders.iter().cloned())
            .collect();
        for item in &mut items {
            let (Decision::Blocked { .. }, Some(folder)) = (&item.file.decision, &item.folder)
            else {
                continue;
            };
            let path = paths::from_stored(&item.chain.path);
            let clears = blocked(&path, &paths::from_stored(folder))
                .is_some_and(|obstacle| cleared(&obstacle.at, &removed, &made));
            if clears {
                item.file.action = Action::Recreate;
                let chosen = Chosen {
                    row,
                    named: named.is_some(),
                    commands: selection.include_command_changes,
                };
                item.file.decision =
                    self.decide(live, &item.chain, &State::Absent, &chosen, true)?;
            }
        }
        Ok(items)
    }

    /// Whether a file goes back. The first rule that applies decides: what is not recorded cannot;
    /// what someone else may have changed in between does not, nor what a command changed when
    /// that is not asked for; what already is as it was counts as restored; and only what still
    /// is as the session left it is replaced. `now`: what is there. `cleared`: what stands in the
    /// way will be gone.
    fn decide(
        &self,
        live: &Live,
        chain: &Chain,
        now: &State,
        chosen: &Chosen,
        cleared: bool,
    ) -> Result<Decision, Fault> {
        let unavailable = |reason: Why| Ok(Decision::Unavailable { reason });
        let conflict = |reason: &str| {
            Ok(Decision::Conflict {
                reason: reason.to_string(),
            })
        };
        let leave = |reason: &str| {
            Ok(Decision::Leave {
                reason: reason.to_string(),
            })
        };
        let path = paths::from_stored(&chain.path);

        // not recorded
        match chosen.row.unavailable() {
            Some(RecordReason::Cleared) => {
                return unavailable(Why::known(
                    RecordReason::Cleared,
                    "the copies of this checkpoint were cleared",
                ));
            }
            Some(RecordReason::Forked) => {
                return unavailable(Why::known(
                    RecordReason::Forked,
                    "the checkpoint is from before the session was forked",
                ));
            }
            _ => {}
        }
        if let Err(why) = self.recorded(live, &chain.path) {
            return unavailable(why);
        }
        if paths::holds_credentials(&chain.path) {
            return unavailable(paths::CREDENTIALS);
        }
        if let State::Unknown(why) = &chain.first {
            return leave(why);
        }
        if let Some(why) = chain.first.uncopied() {
            return unavailable(why.of("what it was is not kept"));
        }
        if let State::File {
            id: ContentId::Sha(name),
            ..
        } = &chain.first
        {
            match self.objects.has(name) {
                Ok(true) => {}
                Ok(false) => return unavailable(NOT_KEPT.of("what it was is not kept")),
                Err(why) => return unavailable(why.of("what it was is not kept")),
            }
        }
        if chain.last.uncopied() == Some(&TOO_SLOW) {
            return unavailable(TOO_SLOW.of("what the session left is not known"));
        }
        if let (State::File { .. }, Some(why)) = (now, now.uncopied()) {
            return unavailable(why.of("what is there now could not be kept"));
        }

        // mixed
        if let Some(why) = &chain.shared {
            return conflict(why);
        }
        if chain.broken {
            return conflict(
                "something else changed it, or may have, between two changes of this session",
            );
        }

        // not asked for
        // A command that moves a file here does not make it: removing it would remove a file
        // that was there before.
        if !chosen.named
            && chain.certainty == Certainty::DuringCommand
            && matches!(chain.first, State::Absent)
            && super::tracker::born_before(&path, chain.first_ms)
        {
            return leave(
                "it is older than the command during which it appeared: it may have been moved \
                 here",
            );
        }
        if !chosen.named {
            match &chain.certainty {
                Certainty::Certain => {}
                Certainty::Unclear { reason } => return leave(reason),
                Certainty::DuringCommand if chosen.commands => {}
                Certainty::DuringCommand => {
                    return leave("it changed during a command of the session");
                }
            }
        }

        let folder = paths::folder_of(&chain.path, &live.stored_folders)
            .map(|folder| paths::from_stored(folder))
            .unwrap_or_default();
        if let Some(Obstacle { reason, .. }) = blocked(&path, &folder).filter(|_| !cleared) {
            // a folder where a file was, or a link above it
            return Ok(Decision::Blocked { reason });
        }
        if only_another_spelling(&path) {
            return conflict("a file whose name differs only in case stands there");
        }
        if now.same(&chain.first) {
            return Ok(Decision::Restore);
        }
        if !chosen.named
            && chain.certainty == Certainty::DuringCommand
            && matches!(chain.first, State::Absent)
        {
            return leave(
                "it is new since the turn began and not as a file tool of the session left it",
            );
        }
        if now.same(&chain.last) {
            return Ok(Decision::Restore);
        }
        let theirs = live.journal.theirs(chain.last_ms)?;
        conflict(if theirs.contains_key(&chain.path) {
            "another session changed it since"
        } else {
            "it is no longer as this session left it"
        })
    }

    fn restore_items(
        &self,
        live: &mut Live,
        (mark, add): (
            RestoreMark,
            &mut dyn FnMut(NewCheckpoint) -> Result<(), Fault>,
        ),
        half: Option<OpenRestore>,
        items: Vec<Item>,
        report: &mut Report,
    ) -> Result<(), Fault> {
        let mut folders = BTreeSet::new();
        // whose names changed
        let mut touched = BTreeSet::new();
        let mut removing = true;
        let mut safety = None;
        let open: Vec<Vec<u8>> = items
            .iter()
            .filter(|item| {
                item.file.action != Action::Keep && item.file.decision == Decision::Restore
            })
            .map(|item| item.chain.path.clone())
            .collect();
        for item in items {
            let already = item.file.action == Action::Keep;
            if removing && item.file.action != Action::Remove {
                removing = false;
                remove_folders(live, &folders, &mut touched, report);
            }
            let outcome = match (&item.file.decision, &item.folder) {
                (Decision::Restore, _) if already => Outcome::Restored,
                (Decision::Restore, Some(folder)) => {
                    let to = match (safety, &half) {
                        (Some(to), _) => to,
                        (None, Some(half)) => {
                            let mut mark = half.mark.clone();
                            let known = &half.mark.files;
                            let new = open.iter().filter(|path| !known.contains(path));
                            mark.files.extend(new.cloned());
                            live.journal.write_checkpoints(&[CheckpointWrite::Restore {
                                seq: half.seq,
                                mark,
                            }])?;
                            safety = Some(half.seq);
                            half.seq
                        }
                        (None, None) => {
                            let seq = live.next_checkpoint()?;
                            let mut mark = mark.clone();
                            mark.files.clone_from(&open);
                            // nothing has changed yet: a journal that takes nothing ends it here
                            add(NewCheckpoint::new(seq, live.files_mark(), Some(mark)))?;
                            live.checkpoint = seq;
                            safety = Some(seq);
                            seq
                        }
                    };
                    let notes = &mut report.notes;
                    let done = self.restore_one(live, &item.chain, folder, to, &mut touched, notes);
                    report.checkpoint = Some(to);
                    match done {
                        Ok(()) if matches!(item.chain.first, State::Absent) => {
                            folders.extend(item.chain.folders.iter().cloned());
                            Outcome::Removed
                        }
                        Ok(()) => Outcome::Restored,
                        Err(why) => Outcome::NotRestored { why },
                    }
                }
                (decision, _) => Outcome::NotRestored {
                    why: decision.clone(),
                },
            };
            report.files.push(RestoredFile {
                folder: item.file.folder,
                path: item.file.path,
                outcome,
                certainty: item.file.certainty,
                already,
                absent: matches!(item.chain.first, State::Absent),
            });
        }
        if removing {
            remove_folders(live, &folders, &mut touched, report);
        }
        self.flush_all(&touched);
        if report.checkpoint.is_none() {
            // what it did before it was cut short is undone by the same checkpoint
            report.checkpoint = match half {
                Some(half) => Some(half.seq),
                None => live.journal.restored_already(mark.to)?,
            };
        }
        Ok(())
    }

    /// Takes one file back, or says why it is as it was.
    fn restore_one(
        &self,
        live: &mut Live,
        chain: &Chain,
        folder: &[u8],
        checkpoint: i64,
        touched: &mut BTreeSet<PathBuf>,
        notes: &mut Vec<String>,
    ) -> Result<(), Decision> {
        let path = paths::from_stored(&chain.path);
        if let Some(Obstacle { reason, .. }) = blocked(&path, &paths::from_stored(folder)) {
            return Err(Decision::Blocked { reason });
        }
        let mut made = Vec::new();
        if !matches!(chain.first, State::Absent) {
            for above in path.ancestors().skip(1) {
                if std::fs::symlink_metadata(above).is_ok() {
                    break;
                }
                made.extend(paths::stored(above));
            }
        }
        touched.extend(path.parent().map(Path::to_path_buf));
        for folder in &made {
            let above = paths::from_stored(folder);
            touched.extend(above.parent().map(Path::to_path_buf));
        }
        let done = self.restore_in(live, chain, &path, &made, checkpoint, notes);
        if done.is_err() {
            for folder in &made {
                let folder = paths::from_stored(folder);
                if folder.parent().is_some_and(paths::unlinked) {
                    let _ = std::fs::remove_dir(folder);
                }
            }
        }
        done
    }

    /// [`Self::restore_one`] once it is known which folders (`made`) it makes. The folder of the
    /// file is opened once: a link put in its place, or above it, leads nothing elsewhere.
    fn restore_in(
        &self,
        live: &mut Live,
        chain: &Chain,
        path: &Path,
        made: &[Vec<u8>],
        checkpoint: i64,
        notes: &mut Vec<String>,
    ) -> Result<(), Decision> {
        let unavailable = |reason: Why| Err(Decision::Unavailable { reason });
        let unwritten = |reason: Why| Decision::Blocked { reason };
        let parent = path.parent().unwrap_or(path);
        let opened = match chain.first {
            State::Absent => Folder::open(parent),
            _ => Folder::make(parent),
        };
        let folder = match opened {
            Ok(folder) => folder,
            // the file is gone, and its folder too
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(changed_meanwhile());
            }
            Err(error) => {
                let what = format!("the folder {} cannot be used", parent.display());
                return Err(unwritten(Why::io(&what, &error, RecordReason::Permission)));
            }
        };
        let spot = folder.spot(path);
        // what is there now, copied before anything happens to it: with the row that says so it is
        // on the disk once `Swap::write` ends
        let (now, _) = look_in(&spot, &self.limits, &self.objects, Keep::Flushed);
        if !now.same(&chain.last) || only_another_spelling(path) {
            return Err(changed_meanwhile());
        }
        if let Some(why) = now.uncopied() {
            return unavailable(why.of("what is there now could not be kept"));
        }
        let bytes = match &chain.first {
            State::File {
                id: ContentId::Sha(name),
                ..
            } => match self.objects.get(name) {
                Ok(bytes) => Some(bytes),
                Err(why) => return unavailable(why.of("what it was is not kept")),
            },
            _ => None,
        };
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let id = live.journal.add_change(&Change {
            id: 0,
            checkpoint,
            call_id: None,
            path: chain.path.clone(),
            source: Source::Restore,
            before: now.clone(),
            after: None,
            folders: made.to_vec(),
            note: Some(
                serde_json::to_string(&chain.first)
                    .map_err(|error| unwritten(unwritable(&error)))?,
            ),
            temp: Some(unique.clone()),
            started_ms: now_ms(),
        });
        let id = id.map_err(|fault| unwritten(fault.why()))?;
        hooks::event("row", path);
        hooks::at("noted", path);
        let swap = Swap::new(
            &self.limits,
            &self.objects,
            &folder,
            path,
            &unique,
            (&now, &chain.first),
        );
        match swap.run(bytes.as_deref()) {
            Ok(false) => {}
            Ok(true) => notes.push(format!(
                "the group of {} could not be kept, since you are not in it: it has another group \
                 now, which may do nothing with it, and others no more than both could before",
                path.display()
            )),
            Err(why) => {
                // an entry that stays is taken up when the journal is next opened
                let _ = live.journal.drop_change(id);
                return Err(why);
            }
        }
        hooks::at("placed", path);
        // the mode is the one the file system took
        let (found, seen) = look_in(&spot, &self.limits, &self.objects, Keep::No);
        let left = if same_content(&found, &chain.first) {
            found
        } else {
            chain.first.clone()
        };
        if let Err(error) = live.journal.end_change(id, Source::Restore, &left, None) {
            notes.push(format!(
                "that {} went back could not be written down: {error}",
                path.display()
            ));
        }
        live.know(chain.path.clone(), left, seen);
        Ok(())
    }
}

impl Inner {
    /// Puts what a restore did on the disk, before it is written down that it ended: the names
    /// in the folders `touched`, and all else each drive was handed.
    fn flush_all(&self, touched: &BTreeSet<PathBuf>) {
        if touched.is_empty() {
            return;
        }
        let store = self.objects.device();
        let mut others: BTreeMap<Option<u64>, Folder> = BTreeMap::new();
        for path in touched {
            // one that is gone was removed since, which the folder above it knows
            let Ok(folder) = Folder::open(path) else {
                continue;
            };
            folder.sync();
            let device = folder.device();
            if device != store {
                others.entry(device).or_insert(folder);
            }
        }
        for folder in others.values() {
            let _ = folder.full_flush();
        }
        let _ = self.objects.full_flush();
    }
}

/// Removes the folders the session's calls made, deepest first, when nothing is left in them.
fn remove_folders(
    live: &Live,
    folders: &BTreeSet<Vec<u8>>,
    touched: &mut BTreeSet<PathBuf>,
    report: &mut Report,
) {
    for stored in folders.iter().rev() {
        let folder = paths::from_stored(stored);
        // `remove_dir` removes a junction itself
        if paths::folder_of(stored, &live.stored_folders).is_some()
            && paths::unlinked(&folder)
            && std::fs::remove_dir(&folder).is_ok()
        {
            report.removed_folders.push(folder.display().to_string());
            touched.extend(folder.parent().map(Path::to_path_buf));
        }
    }
}

fn changed_meanwhile() -> Decision {
    Decision::Conflict {
        reason: "it is no longer as this session left it".into(),
    }
}

fn same_content(a: &State, b: &State) -> bool {
    match (a, b) {
        (State::File { id, .. }, State::File { id: other, .. }) => id == other,
        _ => a.same(b),
    }
}

fn beside(path: &Path, unique: &str, end: &str) -> PathBuf {
    path.with_file_name(format!("{TEMP_PREFIX}{unique}.{end}"))
}

/// The replacing of one file.
struct Swap<'a> {
    limits: &'a Limits,
    objects: &'a Objects,
    folder: &'a Folder,
    path: &'a Path,
    file: Spot<'a>,
    /// What was found there, and is copied.
    now: &'a State,
    target: &'a State,
    /// Where the target is written first, and where what was there goes.
    new: Spot<'a>,
    old: Spot<'a>,
}

impl<'a> Swap<'a> {
    fn new(
        limits: &'a Limits,
        objects: &'a Objects,
        folder: &'a Folder,
        path: &'a Path,
        unique: &str,
        (now, target): (&'a State, &'a State),
    ) -> Self {
        Self {
            limits,
            objects,
            folder,
            path,
            file: folder.spot(path),
            now,
            target,
            new: folder.spot(&beside(path, unique, "new")),
            old: folder.spot(&beside(path, unique, "old")),
        }
    }

    fn look(&self, spot: &Spot) -> State {
        look_in(spot, self.limits, self.objects, Keep::No).0
    }

    /// The folder was moved away: what is done in it now would not be where the file belongs.
    fn in_place(&self) -> Result<(), Decision> {
        if self.folder.in_place() {
            return Ok(());
        }
        Err(Decision::Blocked {
            reason: Why::known(
                RecordReason::FolderMissing,
                "its folder was moved or replaced at this moment",
            ),
        })
    }

    fn failed(error: std::io::Error) -> Decision {
        // the file was removed, or another was made, a moment ago
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists
        ) {
            return changed_meanwhile();
        }
        if error.kind() == std::io::ErrorKind::Unsupported {
            return Decision::Unavailable {
                reason: Why::new(RecordReason::Permission, error.to_string()),
            };
        }
        Decision::Blocked {
            reason: Why::io("it could not be written", &error, RecordReason::Permission),
        }
    }

    /// As [`Self::write`].
    fn run(&self, bytes: Option<&[u8]>) -> Result<bool, Decision> {
        if let State::Absent = self.target {
            // the copy of the file, and the row
            self.objects.full_flush().map_err(Self::failed)?;
            self.in_place()?;
            self.aside()?;
            hooks::at("aside", self.path);
            self.old.discard();
            return Ok(false);
        }
        let other_group = self.write(bytes).inspect_err(|_| self.new.discard())?;
        hooks::at("written", self.path);
        let placed = self.in_place().and_then(|()| {
            if matches!(self.now, State::Absent) {
                self.new.rename_new(&self.file).map_err(Self::failed)
            } else {
                self.exchange()
            }
        });
        if placed.is_err() {
            self.discard_known(&self.new);
        }
        placed?;
        self.readonly();
        Ok(other_group)
    }

    /// Writes the target to `new`, with what the file it replaces carries. It is on the disk when
    /// this returns, with the copy of that file and the row: one full flush for each drive.
    ///
    /// True when what it replaces had a group the new file could not be given.
    fn write(&self, bytes: Option<&[u8]>) -> Result<bool, Decision> {
        use std::io::Write;
        match self.target {
            State::File { mode, .. } => {
                let bytes = bytes.unwrap_or_default();
                let carried = match self.now {
                    State::File { .. } => {
                        let there = self.file.open().map_err(Self::failed)?;
                        let carried =
                            ish_caps::file_tools::Carried::of(&there).map_err(|reason| {
                                Decision::Unavailable {
                                    reason: Why::new(RecordReason::Permission, reason),
                                }
                            })?;
                        Some(carried)
                    }
                    _ => None,
                };
                let mut file = self.new.create().map_err(Self::failed)?;
                file.write_all(bytes).map_err(Self::failed)?;
                hooks::event("write", &self.new.path);
                let mut other_group = false;
                match &carried {
                    Some(carried) => match carried.give(&file, &self.new.path, *mode) {
                        Given::All => {}
                        Given::OtherGroup => other_group = true,
                        Given::Not => {
                            return Err(Decision::Unavailable {
                                reason: Why::known(
                                    RecordReason::Permission,
                                    "its permissions could not be given to a new file",
                                ),
                            });
                        }
                    },
                    #[cfg(unix)]
                    None => file
                        .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(*mode))
                        .map_err(Self::failed)?,
                    #[cfg(not(unix))]
                    None => {
                        let _ = mode;
                    }
                }
                self.store_flushed()?;
                flush::full(&file, &self.new.path).map_err(Self::failed)?;
                Ok(other_group)
            }
            State::Link { target, folder } => {
                self.new
                    .make_link(&paths::from_stored(target), *folder)
                    .map_err(Self::failed)?;
                hooks::event("write", &self.new.path);
                self.store_flushed()?;
                // a link cannot be opened; nor can a folder no one may list
                self.folder
                    .full_flush()
                    .or_else(|_| self.objects.full_flush())
                    .map_err(Self::failed)?;
                Ok(false)
            }
            _ => Err(Decision::Unavailable {
                reason: Why::known(RecordReason::SpecialFile, "what it was is not kept"),
            }),
        }
    }

    /// When the copies are on another drive than the file: the full flush of the file does not
    /// reach them.
    fn store_flushed(&self) -> Result<(), Decision> {
        if self.objects.device() == self.folder.device() {
            return Ok(());
        }
        self.objects.full_flush().map_err(Self::failed)
    }

    /// Windows keeps "read-only" on the file; it is set last, where nothing has to replace it.
    fn readonly(&self) {
        #[cfg(windows)]
        if let State::File { mode: 0o444, .. } = self.target {
            if let Ok(found) = std::fs::metadata(self.path) {
                let mut permissions = found.permissions();
                permissions.set_readonly(true);
                let _ = std::fs::set_permissions(self.path, permissions);
            }
        }
    }

    /// Puts `new` in the file's place and looks at what was there: when that is not what was
    /// expected, someone wrote it a moment ago and it goes back.
    fn exchange(&self) -> Result<(), Decision> {
        match self.new.exchange(&self.file) {
            Ok(true) => {}
            Ok(false) => {
                // two steps where the system has no exchange
                self.aside()?;
                hooks::at("aside", self.path);
                if let Err(error) = self.new.rename_new(&self.file) {
                    if self.old.rename_new(&self.file).is_err() {
                        // someone's new file is there now; what it replaces is copied
                        self.discard_known(&self.old);
                    }
                    return Err(Self::failed(error));
                }
                self.old.discard();
                return Ok(());
            }
            Err(error) => return Err(Self::failed(error)),
        }
        hooks::at("exchanged", self.path);
        if self.look(&self.new).same(self.now) {
            self.new.discard();
            return Ok(());
        }
        match self.new.exchange(&self.file) {
            // written twice in the same moment: neither is thrown away
            Ok(true) if !same_content(&self.look(&self.new), self.target) => {
                Err(self.stranded(&self.new))
            }
            Ok(true) => Err(changed_meanwhile()),
            _ => Err(self.stranded(&self.new)),
        }
    }

    /// Moves the file away and looks at it, as [`Self::exchange`] does.
    fn aside(&self) -> Result<(), Decision> {
        self.file.rename_new(&self.old).map_err(Self::failed)?;
        hooks::at("moved", self.path);
        if self.look(&self.old).same(self.now) {
            return Ok(());
        }
        Err(match self.old.rename_new(&self.file) {
            Ok(()) => changed_meanwhile(),
            Err(_) => self.stranded(&self.old),
        })
    }

    fn stranded(&self, at: &Spot) -> Decision {
        Decision::Conflict {
            reason: format!(
                "something else wrote it at the same moment; what it held is in {}",
                at.path.display()
            ),
        }
    }

    /// Whether what stands at `new` is neither side of this restore, nor the start of the target,
    /// which a process that ended while it wrote leaves. `None`: it cannot be told.
    fn someone_elses(&self, there: &State) -> Option<bool> {
        if matches!(there, State::Absent)
            || same_content(there, self.target)
            || same_content(there, self.now)
        {
            return Some(false);
        }
        let State::File {
            id: ContentId::Sha(name),
            ..
        } = self.target
        else {
            return Some(true);
        };
        let there = self.new.open().and_then(|mut file| {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut bytes).map(|_| bytes)
        });
        match (self.objects.get(name), there) {
            (Ok(target), Ok(there)) => Some(!target.starts_with(&there)),
            _ => None,
        }
    }

    /// Removes a temporary file, but only one whose content is kept elsewhere.
    fn discard_known(&self, temp: &Spot) {
        let there = self.look(temp);
        if same_content(&there, self.target) || same_content(&there, self.now) {
            temp.discard();
        }
    }
}

/// Finishes or takes back a restore that a process did not end. The answer is what the user
/// should know.
pub(super) fn recover(
    limits: &Limits,
    objects: &Objects,
    journal: &Journal,
    change: &Change,
) -> Result<Option<String>, Fault> {
    let path = paths::from_stored(&change.path);
    let unique = change.temp.as_deref().unwrap_or_default();
    let target: State = change
        .note
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(State::Absent);
    let folder = match Folder::open(path.parent().unwrap_or(&path)) {
        Ok(folder) => folder,
        // nothing is there, nor beside it
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            journal.drop_change(change.id)?;
            return Ok(Some(format!(
                "a restore of {} was cut short, and the folder of the file is gone. If the folder was moved and the file is not in it, look there for {TEMP_PREFIX}{unique}.old and {TEMP_PREFIX}{unique}.new",
                paths::shown(&change.path)
            )));
        }
        // it cannot be told now what became of the file: the next opening asks again
        Err(_) => return Ok(None),
    };
    let swap = Swap::new(
        limits,
        objects,
        &folder,
        &path,
        unique,
        (&change.before, &target),
    );
    let mut there = swap.look(&swap.file);
    if matches!(&there, State::Other(why) if *why != A_FOLDER) {
        // it cannot be told now what became of the file: the next opening asks again
        return Ok(None);
    }
    let aside = swap.look(&swap.old);
    if matches!(there, State::Absent) && !matches!(aside, State::Absent) {
        // moved away, and nothing took its place yet; a removal is taken back too
        if swap.old.rename_new(&swap.file).is_ok() {
            there = swap.look(&swap.file);
        }
    }
    // before the exchange `new` is this restore's own, perhaps half written; after it, it is what
    // was replaced
    let mut beside = swap.look(&swap.new);
    if same_content(&there, &target) && swap.someone_elses(&beside) == Some(true) {
        // written a moment before the exchange, which was not looked at any more: it goes back
        if swap.new.exchange(&swap.file).is_ok_and(|done| done) {
            there = swap.look(&swap.file);
            beside = swap.look(&swap.new);
        }
    }
    let replaced = same_content(&beside, &change.before) && !matches!(beside, State::Absent);
    if swap.someone_elses(&beside) == Some(false) {
        swap.new.discard();
    }
    swap.discard_known(&swap.old);
    if same_content(&there, &target) {
        journal.end_change(change.id, Source::Restore, &there, None)
    } else if replaced {
        // it was replaced, and someone changed it since
        journal.end_change(change.id, Source::Restore, &target, None)
    } else {
        journal.drop_change(change.id)
    }?;
    Ok(None)
}

#[cfg(test)]
thread_local! {
    /// A path the file system would answer to although its folder lists another spelling of it.
    pub(crate) static OTHER_SPELLING: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

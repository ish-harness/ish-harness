//! The folders the user trusts, and the rules the user keeps for a folder.
//!
//! Trust is an answer about one folder with what it brings ([`ProjectState::content`]): it holds for the folder at that
//! path (not for another one put there later, nor for a folder inside it) and for exactly the content the user was
//! shown. Anything else is asked again. A linked git worktree that its main repository lists shares that repository's
//! answers and rules: content once answered about is known in each of them, other content (another branch with another
//! hook) is asked about.
//!
//! A store that cannot be relied on (unreadable, changed by another user) is an error: nothing is trusted by it, and
//! it is left as it is.

pub mod project;

use crate::session::rules::{Effect, Rule, RuleSource, Subject};
use crate::session::trust::project::{main_repository, ProjectState};
use crate::settings::ContentHash;
use ish_caps::workspace::{Folder, FolderIdentity};
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// The most answers kept for one folder; an older one is asked again.
const MAX_ANSWERS: usize = 100;
/// The most rules kept for one folder.
pub const MAX_FOLDER_RULES: usize = 500;
/// A larger store is not read.
const MAX_STORE_BYTES: u64 = 16 * 1024 * 1024;
const VERSION: u32 = 1;

/// Why a folder is not trusted now, or that it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustStatus {
    /// The user trusted this folder with exactly this content.
    Trusted,
    /// The user said no to exactly this content: it is not asked again.
    Declined,
    /// Never asked.
    New,
    /// The settings file, or a program it starts, is another one than the user answered about.
    Changed,
    /// Another folder is at the path now.
    Replaced,
    /// The folder holds ish's own data: it cannot be trusted ([`FolderStore::lies_in`]).
    Impossible,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Trusted,
    Declined,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answered {
    content: ContentHash,
    answer: Answer,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    path: String,
    identity: FolderIdentity,
    /// The latest last, each content once; none: only rules are kept.
    answers: Vec<Answered>,
    /// As [`Rule::to_json`] writes them.
    rules: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contents {
    version: u32,
    folders: Vec<Record>,
}

/// The user's answers about folders, and the rules kept for them: `folders.json` in ish's data folder.
#[derive(Clone, Debug)]
pub struct FolderStore {
    path: PathBuf,
}

impl FolderStore {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    /// Whether the user trusts this folder with this content.
    pub fn status(&self, folder: &Folder, content: &ContentHash) -> Result<TrustStatus, String> {
        self.name_of(folder)?;
        if !folder.in_place() {
            return Ok(TrustStatus::Replaced);
        }
        let (home, path) = self.home_of(folder)?;
        let contents = self.read()?;
        let Some(record) = contents.folders.iter().find(|r| r.path == path) else {
            return Ok(TrustStatus::New);
        };
        if record.identity != home.identity() {
            return Ok(TrustStatus::Replaced);
        }
        let known = record.answers.iter().find(|a| a.content == *content);
        Ok(match known.map(|known| known.answer) {
            Some(Answer::Trusted) => TrustStatus::Trusted,
            Some(Answer::Declined) => TrustStatus::Declined,
            None if record.answers.is_empty() => TrustStatus::New,
            None => TrustStatus::Changed,
        })
    }

    /// The folder whose record speaks for `folder`, and its name there: the main repository of a linked worktree, else
    /// the folder itself.
    fn home_of(&self, folder: &Folder) -> Result<(Folder, String), String> {
        let main = main_repository(folder)
            .and_then(|main| Folder::open(&main).ok())
            .and_then(|main| self.name_of(&main).ok().map(|name| (main, name)));
        match main {
            Some(found) => Ok(found),
            None => Ok((folder.clone(), self.name_of(folder)?)),
        }
    }

    /// Records the user's answer about the folder with the content they were shown. Refused when it is another one by
    /// now. Another answer about the same content is replaced; those about other content stay.
    pub fn answer(
        &self,
        folder: &Folder,
        shown: &ContentHash,
        trusted: bool,
    ) -> Result<(), String> {
        self.change_folder(folder, |record| {
            if ProjectState::read(folder)?.content != *shown {
                return Err(format!(
                    "the settings of '{}', or a program they start, changed since they were shown; look at them again",
                    folder.path().display()
                ));
            }
            record.answers.retain(|known| known.content != *shown);
            if record.answers.len() >= MAX_ANSWERS {
                record.answers.remove(0);
            }
            record.answers.push(Answered {
                content: shown.clone(),
                answer: if trusted {
                    Answer::Trusted
                } else {
                    Answer::Declined
                },
            });
            Ok(((), true))
        })
    }

    /// Forgets everything kept for a folder, answers and rules, by path (it may be gone); for a worktree what is kept
    /// for its repository. `Ok(false)`: there was nothing.
    pub fn forget(&self, path: &Path) -> Result<bool, String> {
        let canonical = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let home = Folder::open(&canonical)
            .and_then(|folder| self.home_of(&folder))
            .map_or(canonical, |(home, _)| home.path().to_path_buf());
        self.change(|contents| {
            let before = contents.folders.len();
            contents.folders.retain(|record| {
                let named = Path::new(&record.path);
                named != path && named != home
            });
            let found = contents.folders.len() < before;
            Ok((found, found))
        })
    }

    /// The rules the user kept for this folder's project. One that holds in a single folder is left out in the other
    /// worktrees.
    pub fn rules(&self, folder: &Folder) -> Result<Vec<Rule>, String> {
        self.name_of(folder)?;
        if !folder.in_place() {
            return Ok(Vec::new());
        }
        let (home, path) = self.home_of(folder)?;
        let contents = self.read()?;
        let record = contents
            .folders
            .iter()
            .find(|r| r.path == path && r.identity == home.identity());
        record
            .map_or(&[][..], |record| &record.rules)
            .iter()
            .filter(|kept| {
                let bound = kept.get("folder").and_then(Value::as_str);
                bound.is_none_or(|bound| Path::new(bound).starts_with(folder.path()))
            })
            .map(|kept| {
                Rule::from_json(kept, RuleSource::Folder(folder.path().to_path_buf()))
                    .map_err(|why| self.unusable(&format!("a rule cannot be read: {why}")))
            })
            .collect()
    }

    /// Keeps a rule for the folder. `Ok(false)`: it is kept already.
    pub fn add_rule(&self, folder: &Folder, rule: &Rule) -> Result<bool, String> {
        let kept = kept_rule(folder, rule)?;
        self.change_folder(folder, |record| {
            if record.rules.contains(&kept) {
                return Ok((false, false));
            }
            if record.rules.len() >= MAX_FOLDER_RULES {
                return Err(format!("a folder keeps at most {MAX_FOLDER_RULES} rules"));
            }
            record.rules.push(kept.clone());
            Ok((true, true))
        })
    }

    /// Takes a kept rule out. `Ok(false)`: it is not kept.
    pub fn remove_rule(&self, folder: &Folder, rule: &Rule) -> Result<bool, String> {
        let kept = kept_rule(folder, rule)?;
        self.change_folder(folder, |record| {
            match record.rules.iter().position(|r| *r == kept) {
                Some(at) => {
                    record.rules.remove(at);
                    Ok((true, true))
                }
                None => Ok((false, false)),
            }
        })
    }

    fn unusable(&self, why: &str) -> String {
        format!(
            "the folder store '{}' cannot be used: {why}; no folder is trusted until it is repaired or removed",
            self.path.display()
        )
    }

    /// Whether the store lies in the folder, as it does in the user's home folder. Such a folder cannot be trusted, and
    /// nothing is kept for it.
    pub fn lies_in(&self, folder: &Folder) -> Result<bool, String> {
        // As far as it exists, with links resolved: the store may not have been written yet.
        let mut head = std::path::absolute(&self.path)
            .map_err(|e| self.unusable(&format!("its path is not known: {e}")))?;
        let mut tail = Vec::new();
        let place = loop {
            if let Ok(mut found) = canonicalize(&head) {
                found.extend(tail.iter().rev());
                break found;
            }
            let (Some(name), Some(parent)) = (head.file_name(), head.parent()) else {
                return Err(self.unusable("its folder cannot be found"));
            };
            tail.push(name.to_os_string());
            head = parent.to_path_buf();
        };
        Ok(strip_canonical_prefix(&place, folder.path()).is_some())
    }

    /// The name the folder is recorded under, once it is sure that the store is not inside it.
    fn name_of(&self, folder: &Folder) -> Result<String, String> {
        if self.lies_in(folder)? {
            return Err(format!(
                "'{}' holds ish's own data ('{}'); its settings cannot be trusted and no rule can be kept for it",
                folder.path().display(),
                self.path.display()
            ));
        }
        folder
            .path()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| "a folder whose path is not Unicode cannot be trusted".to_string())
    }

    fn read(&self) -> Result<Contents, String> {
        let empty = Contents {
            version: VERSION,
            folders: Vec::new(),
        };
        let metadata = match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(empty),
            Err(e) => return Err(self.unusable(&e.to_string())),
        };
        if !metadata.is_file() {
            return Err(self.unusable("it is not a regular file"));
        }
        let file = std::fs::File::open(&self.path).map_err(|e| self.unusable(&e.to_string()))?;
        // Of the file that is read, not of one that was at the path before.
        let metadata = file.metadata().map_err(|e| self.unusable(&e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: the call has no preconditions and cannot fail.
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err(self.unusable("it belongs to another user"));
            }
            if metadata.mode() & 0o022 != 0 {
                return Err(self.unusable("other users can write to it"));
            }
        }
        if metadata.len() > MAX_STORE_BYTES {
            return Err(self.unusable("it is too large"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| self.unusable(&e.to_string()))?;
        // Not the parser's own message: it may quote the file.
        let contents: Contents = serde_json::from_slice(&bytes).map_err(|e| {
            self.unusable(&format!("line {} is not what ish writes", e.line().max(1)))
        })?;
        if contents.version != VERSION {
            return Err(self.unusable("another version of ish wrote it"));
        }
        let mut paths: Vec<&str> = contents.folders.iter().map(|r| r.path.as_str()).collect();
        paths.sort_unstable();
        if paths.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(self.unusable("it names a folder twice"));
        }
        Ok(contents)
    }

    /// Changes the store under its lock. `edit` says whether there is something to write.
    fn change<T>(
        &self,
        edit: impl FnOnce(&mut Contents) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        let failed = |e: std::io::Error| format!("the folder store '{}': {e}", self.path.display());
        let dir = match self.path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        ish_data_plane::private_fs::create_private_dir_all(dir).map_err(failed)?;
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock = private_file(false)
            .open(PathBuf::from(lock_path))
            .map_err(failed)?;
        lock.lock().map_err(failed)?;
        let mut contents = self.read()?;
        let (answer, changed) = edit(&mut contents)?;
        if changed {
            contents
                .folders
                .retain(|record| !record.answers.is_empty() || !record.rules.is_empty());
            let mut bytes =
                serde_json::to_vec_pretty(&contents).map_err(|e| self.unusable(&e.to_string()))?;
            bytes.push(b'\n');
            let mut temporary = self.path.clone().into_os_string();
            temporary.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
            let temporary = PathBuf::from(temporary);
            let written = (|| {
                let mut file = private_file(true).open(&temporary)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                drop(file);
                std::fs::rename(&temporary, &self.path)?;
                #[cfg(unix)]
                let _ = std::fs::File::open(dir).and_then(|dir| dir.sync_all());
                Ok(())
            })();
            if let Err(error) = written {
                let _ = std::fs::remove_file(&temporary);
                return Err(failed(error));
            }
        }
        // The lock ends with its file.
        drop(lock);
        Ok(answer)
    }

    /// [`Self::change`] of the folder's record. A record of another folder that was at the path is left behind.
    fn change_folder<T>(
        &self,
        folder: &Folder,
        edit: impl FnOnce(&mut Record) -> Result<(T, bool), String>,
    ) -> Result<T, String> {
        self.name_of(folder)?;
        let (home, path) = self.home_of(folder)?;
        self.change(|contents| {
            if !folder.in_place() {
                return Err(format!(
                    "the folder '{}' was removed or replaced",
                    folder.path().display()
                ));
            }
            contents
                .folders
                .retain(|r| r.path != path || r.identity == home.identity());
            let at = match contents.folders.iter().position(|r| r.path == path) {
                Some(at) => at,
                None => {
                    contents.folders.push(Record {
                        path,
                        identity: home.identity(),
                        answers: Vec::new(),
                        rules: Vec::new(),
                    });
                    contents.folders.len() - 1
                }
            };
            edit(&mut contents.folders[at])
        })
    }
}

fn kept_rule(folder: &Folder, rule: &Rule) -> Result<Value, String> {
    if rule.effect == Effect::Ask {
        return Err("a rule kept for a project allows or rejects".into());
    }
    if rule.subject == Subject::Tool("bash".into()) {
        return Err("a rule kept for a project names the command".into());
    }
    let value = rule.to_json();
    // One that could not be read back would make the whole store unusable.
    Rule::from_json(&value, RuleSource::Folder(folder.path().into()))?;
    Ok(value)
}

/// Options to open a file for writing that only its owner can read; `new`: it must not exist.
fn private_file(new: bool) -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(!new).create_new(new);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Work {
        dir: tempfile::TempDir,
    }

    fn work() -> Work {
        let work = Work {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(work.path("project/inner")).unwrap();
        work
    }

    impl Work {
        fn path(&self, name: &str) -> PathBuf {
            canonicalize(self.dir.path()).unwrap().join(name)
        }
        fn file(&self) -> PathBuf {
            self.path("data/ish/folders.json")
        }
        /// A new store object each time: everything it knows comes from the disk.
        fn store(&self) -> FolderStore {
            FolderStore::new(&self.file())
        }
        fn folder(&self, name: &str) -> Folder {
            Folder::open(&self.path(name)).unwrap()
        }
        fn settings(&self, text: &str) -> ContentHash {
            std::fs::create_dir_all(self.path("project/.ish")).unwrap();
            std::fs::write(self.path("project/.ish/settings.json"), text).unwrap();
            self.content("project")
        }
        fn content(&self, name: &str) -> ContentHash {
            content(&self.folder(name)).unwrap()
        }
        fn status(&self, name: &str) -> TrustStatus {
            let content = self.content(name);
            self.store().status(&self.folder(name), &content).unwrap()
        }
    }

    fn content(folder: &Folder) -> Result<ContentHash, String> {
        ProjectState::read(folder).map(|state| state.content)
    }

    impl FolderStore {
        /// An answer about what is there now.
        fn say(&self, folder: &Folder, trusted: bool) -> Result<(), String> {
            self.answer(folder, &content(folder)?, trusted)
        }
    }

    fn rule(value: Value) -> Rule {
        Rule::from_json(&value, RuleSource::Session).unwrap()
    }

    fn fetch_page() -> Rule {
        rule(json!({"kind": "tool", "tool": "fetch_page", "effect": "allow"}))
    }

    #[test]
    fn an_answer_holds_for_exactly_the_content_shown_and_outlives_the_program() {
        let work = work();
        let (one, two) = (
            "{\"default_mode\": \"ask\"}",
            "{\"default_mode\": \"auto\"}",
        );
        work.settings(one);
        assert_eq!(work.status("project"), TrustStatus::New);
        assert!(!work.file().exists());
        let folder = work.folder("project");
        work.store().say(&folder, true).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.settings(two);
        assert_eq!(work.status("project"), TrustStatus::Changed);
        work.store().say(&folder, false).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Declined);
        // Content that was answered about before is known: a no about other content took nothing back.
        work.settings(one);
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        // A no about the trusted content does, for that content.
        work.store().say(&folder, false).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Declined);
        assert!(!std::fs::read_to_string(work.file())
            .unwrap()
            .contains("trusted"));
        assert!(work.store().forget(&work.path("project")).unwrap());
        assert!(!work.store().forget(&work.path("project")).unwrap());
        assert_eq!(work.status("project"), TrustStatus::New);
    }

    #[test]
    fn a_settings_file_that_appears_after_the_answer_is_asked_about() {
        let work = work();
        work.store().say(&work.folder("project"), true).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.settings("{}");
        assert_eq!(work.status("project"), TrustStatus::Changed);
    }

    #[test]
    fn an_answer_about_content_that_is_no_longer_there_is_refused() {
        let work = work();
        let folder = work.folder("project");
        let none = work.content("project");
        let shown = work.settings("{}");
        work.settings("{\"hooks\": {}}");
        for shown in [shown, none] {
            let error = work.store().answer(&folder, &shown, true).unwrap_err();
            assert!(error.contains("changed since they were shown"), "{error}");
        }
        assert!(!work.file().exists());
        assert_eq!(work.status("project"), TrustStatus::New);
    }

    /// `project` with the linked worktrees `w` and `v`, which it lists, and `clone`, whose `.git` file says it is `w`.
    fn worktrees() -> Work {
        let work = work();
        for (name, entry) in [("w", "w"), ("v", "v"), ("clone", "w")] {
            let entry = work.path("project/.git/worktrees").join(entry);
            std::fs::create_dir_all(&entry).unwrap();
            std::fs::create_dir_all(work.path(name)).unwrap();
            let link = work.path(name).join(".git");
            std::fs::write(&link, format!("gitdir: {}\n", entry.display())).unwrap();
            if name != "clone" {
                std::fs::write(entry.join("gitdir"), link.to_str().unwrap()).unwrap();
            }
        }
        work
    }

    impl Work {
        /// A branch whose settings run the hook `check.sh` with this text.
        fn branch(&self, name: &str, hook: &str) {
            let settings = json!({"hooks": {"before_tool": [{"command": ["./check.sh"]}]}});
            std::fs::create_dir_all(self.path(name).join(".ish")).unwrap();
            std::fs::write(
                self.path(name).join(".ish/settings.json"),
                settings.to_string(),
            )
            .unwrap();
            std::fs::write(self.path(name).join("check.sh"), hook).unwrap();
        }
    }

    /// Checking out an untrusted branch in a new worktree of a trusted repository.
    #[test]
    fn a_worktree_shares_the_answer_and_a_branch_with_another_hook_asks() {
        let work = worktrees();
        for name in ["project", "w", "v"] {
            work.branch(name, "one");
        }
        work.store().say(&work.folder("project"), true).unwrap();
        assert_eq!(work.status("w"), TrustStatus::Trusted);
        // The settings file is the same; the script is not.
        work.branch("w", "two");
        assert_eq!(work.status("w"), TrustStatus::Changed);
        work.store().say(&work.folder("w"), true).unwrap();
        assert_eq!(work.status("w"), TrustStatus::Trusted);
        // The answer is the repository's: it is known in every worktree with that content, and nothing else changed.
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.branch("v", "two");
        assert_eq!(work.status("v"), TrustStatus::Trusted);
        work.branch("v", "three");
        assert_eq!(work.status("v"), TrustStatus::Changed);
    }

    #[test]
    fn a_folder_that_fakes_a_git_file_is_not_trusted() {
        let work = worktrees();
        for name in ["project", "clone"] {
            work.branch(name, "one");
        }
        let project = work.folder("project");
        work.store().say(&project, true).unwrap();
        work.store().add_rule(&project, &fetch_page()).unwrap();
        assert_eq!(work.status("clone"), TrustStatus::New);
        assert_eq!(work.store().rules(&work.folder("clone")).unwrap(), []);
        // Nor does its answer reach the repository it names.
        work.branch("clone", "two");
        work.store().say(&work.folder("clone"), true).unwrap();
        work.branch("project", "two");
        assert_eq!(work.status("project"), TrustStatus::Changed);
    }

    #[test]
    fn a_projects_rules_hold_in_every_listed_worktree() {
        let work = worktrees();
        let bound = rule(
            json!({"kind": "command_exact", "command": "make", "effect": "allow",
            "folder": work.path("w")}),
        );
        let store = work.store();
        assert!(store.add_rule(&work.folder("w"), &fetch_page()).unwrap());
        assert!(store.add_rule(&work.folder("w"), &bound).unwrap());
        for (name, rules) in [("project", 1), ("v", 1), ("w", 2)] {
            let kept = store.rules(&work.folder(name)).unwrap();
            assert_eq!(kept.len(), rules, "{name}");
            assert!(kept
                .iter()
                .all(|rule| rule.source == RuleSource::Folder(work.path(name))));
        }
        assert!(store.remove_rule(&work.folder("v"), &fetch_page()).unwrap());
        assert_eq!(store.rules(&work.folder("project")).unwrap(), []);
        // Taking back what is kept, from a worktree.
        assert!(store.forget(&work.path("v")).unwrap());
        assert_eq!(store.rules(&work.folder("w")).unwrap(), []);
    }

    #[test]
    fn trust_does_not_reach_a_folder_inside_or_around() {
        let work = work();
        work.store().say(&work.folder("project"), true).unwrap();
        assert_eq!(work.status("project/inner"), TrustStatus::New);
        let error = work
            .store()
            .status(&work.folder("."), &work.content("."))
            .unwrap_err();
        assert!(error.contains("ish's own data"), "{error}");
    }

    #[test]
    fn a_moved_folder_is_new_and_one_put_in_its_place_is_replaced() {
        let work = work();
        let nothing = work.content("project/inner");
        let folder = work.folder("project");
        let allow = fetch_page();
        work.store().say(&folder, true).unwrap();
        assert!(work.store().add_rule(&folder, &allow).unwrap());
        std::fs::rename(work.path("project"), work.path("moved")).unwrap();
        assert_eq!(work.status("moved"), TrustStatus::New);
        assert_eq!(work.store().rules(&work.folder("moved")).unwrap(), []);
        // The handle opened before the move.
        assert_eq!(
            work.store().status(&folder, &nothing).unwrap(),
            TrustStatus::Replaced
        );
        assert!(work.store().say(&folder, true).is_err());
        std::fs::create_dir(work.path("project")).unwrap();
        // Windows may give a new folder the creation time of the one that had its name just before.
        #[cfg(unix)]
        {
            assert_eq!(work.status("project"), TrustStatus::Replaced);
            let new = work.folder("project");
            assert_eq!(work.store().rules(&new).unwrap(), []);
            // The old record goes when the new folder gets one: its rules do not come back.
            work.store().say(&new, true).unwrap();
            assert_eq!(work.status("project"), TrustStatus::Trusted);
            assert_eq!(work.store().rules(&new).unwrap(), []);
            assert!(!std::fs::read_to_string(work.file())
                .unwrap()
                .contains("fetch_page"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_folder_is_the_folder_and_a_link_as_its_settings_is_refused() {
        let work = work();
        std::os::unix::fs::symlink(work.path("project"), work.path("alias")).unwrap();
        work.store().say(&work.folder("alias"), true).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        std::fs::write(work.path("elsewhere"), "{}").unwrap();
        std::fs::create_dir(work.path("project/.ish")).unwrap();
        let link = work.path("project/.ish/settings.json");
        std::os::unix::fs::symlink(work.path("elsewhere"), &link).unwrap();
        assert!(work.store().say(&work.folder("project"), true).is_err());
    }

    #[test]
    fn a_store_that_cannot_be_relied_on_trusts_nothing_and_stays_as_it_is() {
        let work = work();
        let nothing = work.content("project/inner");
        let folder = work.folder("project");
        work.store().say(&folder, true).unwrap();
        let good = std::fs::read_to_string(work.file()).unwrap();
        let twice: Value = {
            let mut contents: Value = serde_json::from_str(&good).unwrap();
            let first = contents["folders"][0].clone();
            contents["folders"].as_array_mut().unwrap().push(first);
            contents
        };
        for bad in [
            String::new(),
            "{".into(),
            "[]".into(),
            good.replace("\"version\": 1", "\"version\": 2"),
            good.replace("\"trusted\"", "\"yes sk-value\""),
            good.replace("\"rules\"", "\"other\""),
            good[..good.len() / 2].into(),
            twice.to_string(),
        ] {
            assert_ne!(bad, good);
            std::fs::write(work.file(), &bad).unwrap();
            let store = work.store();
            let error = store.status(&folder, &nothing).unwrap_err();
            assert!(!error.contains("sk-value"), "{error}");
            assert!(store.say(&folder, true).is_err(), "{bad}");
            assert!(store.forget(folder.path()).is_err());
            assert!(store.rules(&folder).is_err());
            assert_eq!(std::fs::read_to_string(work.file()).unwrap(), bad);
        }
        std::fs::write(work.file(), &good).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
    }

    #[cfg(unix)]
    #[test]
    fn the_store_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let work = work();
        let nothing = work.content("project/inner");
        let folder = work.folder("project");
        work.store().say(&folder, true).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&work.file()), 0o600);
        assert_eq!(mode(work.file().parent().unwrap()), 0o700);
        // No temporary file is left.
        let names = std::fs::read_dir(work.file().parent().unwrap()).unwrap();
        assert_eq!(names.count(), 2);
        for open in [0o620, 0o602] {
            let permissions = std::fs::Permissions::from_mode(open);
            std::fs::set_permissions(work.file(), permissions).unwrap();
            let error = work.store().status(&folder, &nothing).unwrap_err();
            assert!(error.contains("other users can write"), "{error}");
            assert!(work.store().say(&folder, true).is_err());
        }
        // A link in the store's place, to a store that would be fine.
        std::fs::set_permissions(work.file(), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::rename(work.file(), work.path("real.json")).unwrap();
        std::os::unix::fs::symlink(work.path("real.json"), work.file()).unwrap();
        assert!(work.store().status(&folder, &nothing).is_err());
    }

    #[test]
    fn a_store_inside_the_project_is_refused() {
        let work = work();
        let nothing = work.content("project/inner");
        let folder = work.folder("project");
        for place in ["project/folders.json", "project/new/deep/folders.json"] {
            let store = FolderStore::new(&work.path(place));
            assert!(store.status(&folder, &nothing).is_err());
            assert!(store.say(&folder, true).is_err());
            assert!(store.rules(&folder).is_err());
            let allow = fetch_page();
            assert!(store.add_rule(&folder, &allow).is_err());
            assert!(!work.path(place).exists());
        }
        // Through a link, too.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(work.path("project"), work.path("alias")).unwrap();
            let store = FolderStore::new(&work.path("alias/folders.json"));
            assert!(store.status(&folder, &nothing).is_err());
        }
    }

    #[test]
    fn rules_are_kept_for_the_folder_apart_from_the_answer() {
        let work = work();
        let folder = work.folder("project");
        let command = |effect: &str| {
            rule(json!({"kind": "command_prefix", "words": ["cargo", "test"], "effect": effect}))
        };
        let (allow, deny) = (command("allow"), command("reject"));
        assert!(work.store().add_rule(&folder, &allow).unwrap());
        assert!(!work.store().add_rule(&folder, &allow).unwrap());
        assert!(work.store().add_rule(&folder, &deny).unwrap());
        // A kept rule is no trust, and an answer keeps the rules.
        assert_eq!(work.status("project"), TrustStatus::New);
        work.store().say(&folder, true).unwrap();
        let source = RuleSource::Folder(folder.path().to_path_buf());
        let kept = |rule: &Rule| Rule {
            source: source.clone(),
            ..rule.clone()
        };
        assert_eq!(
            work.store().rules(&folder).unwrap(),
            [kept(&allow), kept(&deny)]
        );
        assert_eq!(
            work.store().rules(&work.folder("project/inner")).unwrap(),
            []
        );
        assert!(work.store().remove_rule(&folder, &kept(&allow)).unwrap());
        assert!(!work.store().remove_rule(&folder, &allow).unwrap());
        assert!(work.store().forget(folder.path()).unwrap());
        assert_eq!(work.store().rules(&folder).unwrap(), []);
        assert_eq!(work.status("project"), TrustStatus::New);
        assert!(work.store().add_rule(&folder, &deny).unwrap());
        assert!(work.store().forget(folder.path()).unwrap(), "rules alone");
        assert!(work.store().add_rule(&folder, &deny).unwrap());
        for refused in [
            rule(json!({"kind": "tool", "tool": "fetch_page", "effect": "ask"})),
            rule(json!({"kind": "tool", "tool": "bash", "effect": "reject"})),
            // Fine in the user's own file, but a folder's rule stays in the folder.
            rule(json!({"kind": "edit", "path": "/etc", "effect": "allow"})),
            rule(
                json!({"kind": "command_exact", "command": "make", "folder": "/etc", "effect": "allow"}),
            ),
            // Kept for good, a command would run outside the sandbox for good.
            rule(
                json!({"kind": "command_prefix", "words": ["mytool"], "effect": "allow", "unconfined": true, "folder": folder.path()}),
            ),
        ] {
            assert!(work.store().add_rule(&folder, &refused).is_err());
        }
        assert_eq!(work.store().rules(&folder).unwrap(), [kept(&deny)]);
    }

    #[test]
    fn a_folder_keeps_a_bounded_number_of_rules() {
        let work = work();
        let folder = work.folder("project");
        let numbered =
            |n: usize| rule(json!({"kind": "tool", "tool": format!("t{n}"), "effect": "allow"}));
        assert!(work.store().add_rule(&folder, &numbered(0)).unwrap());
        let mut contents: Value =
            serde_json::from_slice(&std::fs::read(work.file()).unwrap()).unwrap();
        contents["folders"][0]["rules"] = (1..=MAX_FOLDER_RULES)
            .map(|n| numbered(n).to_json())
            .collect();
        std::fs::write(work.file(), contents.to_string()).unwrap();
        assert!(work.store().add_rule(&folder, &numbered(0)).is_err());
        assert!(work.store().remove_rule(&folder, &numbered(7)).unwrap());
        assert!(work.store().add_rule(&folder, &numbered(0)).unwrap());
    }

    #[test]
    fn writers_at_the_same_time_lose_nothing() {
        let work = work();
        let nothing = work.content("project/inner");
        let folders: Vec<Folder> = (0..8)
            .map(|n| {
                std::fs::create_dir(work.path(&format!("p{n}"))).unwrap();
                work.folder(&format!("p{n}"))
            })
            .collect();
        std::thread::scope(|scope| {
            for folder in &folders {
                scope.spawn(|| {
                    for n in 0..5 {
                        let trusted = n % 2 == 0;
                        work.store().say(folder, trusted).unwrap();
                        // A reader never meets a half-written store.
                        work.store().status(folder, &nothing).unwrap();
                    }
                });
            }
        });
        for folder in &folders {
            assert_eq!(
                work.store().status(folder, &nothing).unwrap(),
                TrustStatus::Trusted
            );
        }
    }
}

//! The folders the user trusts, and the rules the user keeps for a project, in the session store.
//!
//! Trust is an answer about one folder with what it brings ([`ProjectState::content`]): it holds for the folder at that
//! path (not for another one put there later, nor for a folder inside it) and for exactly the content the user was
//! shown. Anything else is asked again. A linked git worktree that its main repository lists shares that repository's
//! answers and rules: content once answered about is known in each of them, other content (another branch with another
//! hook) is asked about.
//!
//! An answer or a rule that cannot be read is an error: nothing is trusted by it.

pub mod project;

use crate::session::rules::{Effect, Rule, RuleSource, Subject};
use crate::session::store::{FolderWrite, SessionStore, StoreError};
use crate::session::trust::project::{main_repository, ProjectState};
use crate::settings::ContentHash;
use ish_caps::workspace::Folder;
use ish_data_plane::events::{self, TrustDecision};
use ish_data_plane::paths::{canonicalize, strip_canonical_prefix};
use std::path::Path;
use std::sync::Arc;

/// The most rules kept for one project.
pub const MAX_FOLDER_RULES: usize = 500;

/// Why a folder is not trusted now, or that it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustStatus {
    /// The user trusted this folder with exactly this content.
    Trusted,
    /// The user said no to exactly this content: it is not asked again.
    Declined,
    /// Never asked about this folder with this content.
    New,
    /// The folder holds ish's own data: it cannot be trusted ([`FolderStore::lies_in`]).
    Impossible,
}

/// The user's answers about folders, and the rules kept for them.
#[derive(Clone)]
pub struct FolderStore {
    store: Arc<SessionStore>,
    /// Whose functions the rules about an application's functions are of.
    agent: String,
}

fn failed(error: StoreError) -> String {
    error.to_string()
}

impl FolderStore {
    pub fn new(store: Arc<SessionStore>, agent: String) -> Self {
        Self { store, agent }
    }

    /// Where the rules about this agent's application's functions are kept for `project`: two applications that share
    /// a store and a folder have functions of the same name that do different things.
    fn of_functions(&self, project: &str) -> String {
        format!("{project}\n{}", self.agent)
    }

    /// Every rule kept for `project` that holds for this agent.
    fn kept_for(&self, project: &str) -> Result<Vec<events::Rule>, String> {
        let mut kept = self.store.project_rules(project).map_err(failed)?;
        let own = self.store.project_rules(&self.of_functions(project));
        // Under each key, only what is kept there: a folder's name may spell the other key.
        kept.retain(|rule| rule.kind != events::RuleKind::AppTool);
        let own = own.map_err(failed)?.into_iter();
        kept.extend(own.filter(|rule| rule.kind == events::RuleKind::AppTool));
        Ok(kept)
    }

    /// Whether the user trusts this folder with this content.
    pub fn status(&self, folder: &Folder, content: &ContentHash) -> Result<TrustStatus, String> {
        if self.lies_in(folder)? {
            return Ok(TrustStatus::Impossible);
        }
        if !folder.in_place() {
            return Ok(TrustStatus::New);
        }
        let project = self.project_of(folder)?;
        let said = self.store.trust_decision(&project, content.as_str());
        Ok(match said.map_err(failed)? {
            Some(TrustDecision::Trusted) => TrustStatus::Trusted,
            Some(TrustDecision::Declined) => TrustStatus::Declined,
            None => TrustStatus::New,
        })
    }

    /// The name of the folder's project: the path of the folder and what tells it from another one put there. For a
    /// linked worktree it is that of its main repository.
    fn project_of(&self, folder: &Folder) -> Result<String, String> {
        let main = main_repository(folder)
            .and_then(|main| Folder::open(&main).ok())
            .and_then(|main| self.name_of(&main).ok());
        main.map_or_else(|| self.name_of(folder), Ok)
    }

    /// The user's answer about the folder with the content they were shown, to be stored. Refused when it is another one
    /// by now.
    pub(crate) fn answering(
        &self,
        folder: &Folder,
        shown: &ContentHash,
        decision: TrustDecision,
    ) -> Result<FolderWrite, String> {
        let project = self.project_to_change(folder)?;
        if ProjectState::read(folder)?.content != *shown {
            return Err(format!(
                "the settings of '{}', or a program they start, changed since they were shown; look at them again",
                folder.path().display()
            ));
        }
        Ok(FolderWrite::Trust {
            project,
            content: shown.as_str().to_string(),
            decision,
        })
    }

    /// The rules the user kept for this folder's project, as they are stored. One that holds in a single folder is left
    /// out in the other worktrees.
    pub fn stored_rules(&self, folder: &Folder) -> Result<Vec<events::Rule>, String> {
        if self.lies_in(folder)? || !folder.in_place() {
            return Ok(Vec::new());
        }
        let mut kept = self.kept_for(&self.project_of(folder)?)?;
        kept.retain(|rule| {
            let bound = rule.cwd.iter().chain(&rule.folder);
            bound
                .into_iter()
                .all(|at| Path::new(at).starts_with(folder.path()))
        });
        Ok(kept)
    }

    /// [`Self::stored_rules`], to decide by.
    pub fn rules(&self, folder: &Folder) -> Result<Vec<Rule>, String> {
        let source = RuleSource::Folder(folder.path().to_path_buf());
        let kept = self.stored_rules(folder)?;
        let kept = kept
            .iter()
            .map(|rule| Rule::from_wire(rule, source.clone()));
        kept.collect()
    }

    /// The rule as it is offered for the folder's project and kept. The same rule has one id in a project, whichever
    /// worktree it was kept from. `Err`: why it cannot be kept.
    pub fn as_kept(&self, folder: &Folder, rule: &Rule) -> Result<events::Rule, String> {
        let source = RuleSource::Folder(folder.path().to_path_buf());
        let mut project = self.project_to_change(folder)?;
        if matches!(rule.subject, Subject::AppTool(_)) {
            project = self.of_functions(&project);
        }
        let what = serde_json::json!([project, rule.to_json()]).to_string();
        let id = crate::crypto::hash_sha256(what.as_bytes())[..16].to_string();
        let rule = Rule {
            source,
            stored_id: Some(id),
            ..rule.clone()
        }
        .to_wire(events::rfc3339(SessionStore::now_ms()));
        may_be_kept(folder, &rule)?;
        Ok(rule)
    }

    /// Rules to be kept for the folder's project, all or none: those that are not kept already.
    pub(crate) fn adding(
        &self,
        folder: &Folder,
        rules: &[events::Rule],
    ) -> Result<(Vec<events::Rule>, FolderWrite), String> {
        for rule in rules {
            may_be_kept(folder, rule)?;
        }
        let mut project = self.project_to_change(folder)?;
        // the rules of one answer are of one kind
        if rules
            .iter()
            .any(|rule| rule.kind == events::RuleKind::AppTool)
        {
            project = self.of_functions(&project);
        }
        let kept = self.store.project_rules(&project).map_err(failed)?;
        let known = |rule: &events::Rule| kept.iter().any(|known| known.rule_id == rule.rule_id);
        let new: Vec<events::Rule> = rules.iter().filter(|rule| !known(rule)).cloned().collect();
        if !new.is_empty() && kept.len() + new.len() > MAX_FOLDER_RULES {
            return Err(format!("a project keeps at most {MAX_FOLDER_RULES} rules"));
        }
        let rows = new.iter().map(|rule| {
            let json = serde_json::to_string(rule).map_err(|error| error.to_string())?;
            Ok((rule.rule_id.clone(), json))
        });
        let write = FolderWrite::AddRules {
            project,
            rows: rows.collect::<Result<_, String>>()?,
            most: MAX_FOLDER_RULES,
        };
        Ok((new, write))
    }

    /// A kept rule to be taken out.
    pub(crate) fn removing(&self, folder: &Folder, rule_id: &str) -> Result<FolderWrite, String> {
        let mut project = self.project_to_change(folder)?;
        let own = self.of_functions(&project);
        let of_own = self.store.project_rules(&own).map_err(failed)?;
        if of_own.iter().any(|rule| rule.rule_id == rule_id) {
            project = own;
        }
        Ok(FolderWrite::RemoveRule {
            project,
            rule_id: rule_id.to_string(),
        })
    }

    /// Every answer about the folder's project, to be taken back.
    pub(crate) fn forgetting(&self, folder: &Folder) -> Result<FolderWrite, String> {
        let project = self.project_to_change(folder)?;
        Ok(FolderWrite::ForgetTrust { project })
    }

    /// Stores it on its own, outside a session.
    pub(crate) fn write(&self, write: &FolderWrite) -> Result<bool, String> {
        self.store.write_folder(write).map_err(failed)
    }

    /// Whether the store lies in the folder, as it does in the user's home folder. Such a folder cannot be trusted, and
    /// nothing is kept for it.
    pub fn lies_in(&self, folder: &Folder) -> Result<bool, String> {
        let Some(path) = self.store.path() else {
            return Ok(false);
        };
        let place = canonicalize(path).map_err(|e| {
            format!(
                "the session store '{}' cannot be found: {e}",
                path.display()
            )
        })?;
        Ok(strip_canonical_prefix(&place, folder.path()).is_some())
    }

    /// The name the folder is recorded under, once it is sure that the store is not inside it.
    fn name_of(&self, folder: &Folder) -> Result<String, String> {
        if self.lies_in(folder)? {
            return Err(format!("'{}': {HOLDS_ISHS_DATA}", folder.path().display()));
        }
        let path = folder
            .path()
            .to_str()
            .ok_or("a folder whose path is not Unicode cannot be trusted")?;
        let identity = folder.identity();
        Ok(format!(
            "{path}#{:x}-{:x}",
            identity.file_id, identity.created_ns
        ))
    }

    /// [`Self::project_of`] a folder that is there.
    fn project_to_change(&self, folder: &Folder) -> Result<String, String> {
        let project = self.project_of(folder)?;
        if !folder.in_place() {
            return Err(format!(
                "the folder '{}' was removed or replaced",
                folder.path().display()
            ));
        }
        Ok(project)
    }
}

pub(crate) const HOLDS_ISHS_DATA: &str =
    "the folder holds ish's own data; its settings cannot be trusted and no rule can be kept for it";

/// Whether the rule may hold for a project in every later session.
fn may_be_kept(folder: &Folder, rule: &events::Rule) -> Result<(), String> {
    let read = Rule::from_wire(rule, RuleSource::Folder(folder.path().into()))?;
    if read.unconfined {
        return Err("a rule kept for a project does not end the confinement".into());
    }
    if read.effect == Effect::Ask {
        return Err("a rule kept for a project allows or rejects".into());
    }
    // Nor does an app's function of that name get one.
    if matches!(&read.subject, Subject::Tool(name) | Subject::AppTool(name) if name == "bash") {
        return Err("a rule kept for a project names the command".into());
    }
    let mut bound = rule.cwd.iter().chain(&rule.folder);
    if !bound.all(|at| Path::new(at).starts_with(folder.path())) {
        return Err("a rule kept for a project stays in its folder".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::path::PathBuf;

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
            self.path("data/ish/sessions.db")
        }
        /// A new store object each time: everything it knows comes from the disk.
        fn store(&self) -> FolderStore {
            FolderStore::new(
                Arc::new(SessionStore::open(&self.file()).unwrap()),
                "ish".into(),
            )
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
            let decision = if trusted {
                TrustDecision::Trusted
            } else {
                TrustDecision::Declined
            };
            let answer = self.answering(folder, &content(folder)?, decision)?;
            self.write(&answer).map(drop)
        }

        /// Keeps one rule; whether it is new.
        fn keep(&self, folder: &Folder, rule: &Rule) -> Result<bool, String> {
            let rule = self.as_kept(folder, rule)?;
            let (new, write) = self.adding(folder, &[rule])?;
            assert!(self.write(&write)?);
            Ok(!new.is_empty())
        }

        fn drop_rule(&self, folder: &Folder, rule: &Rule) -> Result<bool, String> {
            self.write(&self.removing(folder, &self.as_kept(folder, rule)?.rule_id)?)
        }

        /// The kept rules as an answer states them.
        fn kept(&self, folder: &Folder) -> Vec<Value> {
            let rules = self.rules(folder).unwrap();
            let own = RuleSource::Folder(folder.path().to_path_buf());
            assert!(rules.iter().all(|rule| rule.source == own));
            rules.iter().map(Rule::to_json).collect()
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
        let folder = work.folder("project");
        work.store().say(&folder, true).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.settings(two);
        assert_eq!(work.status("project"), TrustStatus::New);
        work.store().say(&folder, false).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Declined);
        // Content that was answered about before is known: a no about other content took nothing back.
        work.settings(one);
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        // A no about the trusted content does, for that content.
        work.store().say(&folder, false).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Declined);
    }

    #[test]
    fn a_settings_file_that_appears_after_the_answer_is_asked_about() {
        let work = work();
        work.store().say(&work.folder("project"), true).unwrap();
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.settings("{}");
        assert_eq!(work.status("project"), TrustStatus::New);
    }

    #[test]
    fn an_answer_about_content_that_is_no_longer_there_is_refused() {
        let work = work();
        let folder = work.folder("project");
        let none = work.content("project");
        let shown = work.settings("{}");
        work.settings("{\"hooks\": []}");
        for shown in [shown, none] {
            let error = work
                .store()
                .answering(&folder, &shown, TrustDecision::Trusted)
                .err()
                .unwrap();
            assert!(error.contains("changed since they were shown"), "{error}");
        }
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
            let settings = json!({"hooks": [{"event": "before_tool", "command": ["./check.sh"]}]});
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
        assert_eq!(work.status("w"), TrustStatus::New);
        work.store().say(&work.folder("w"), true).unwrap();
        assert_eq!(work.status("w"), TrustStatus::Trusted);
        // The answer is the repository's: it is known in every worktree with that content, and nothing else changed.
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        work.branch("v", "two");
        assert_eq!(work.status("v"), TrustStatus::Trusted);
        work.branch("v", "three");
        assert_eq!(work.status("v"), TrustStatus::New);
    }

    #[test]
    fn a_folder_that_fakes_a_git_file_is_not_trusted() {
        let work = worktrees();
        for name in ["project", "clone"] {
            work.branch(name, "one");
        }
        let project = work.folder("project");
        work.store().say(&project, true).unwrap();
        work.store().keep(&project, &fetch_page()).unwrap();
        assert_eq!(work.status("clone"), TrustStatus::New);
        assert_eq!(work.store().rules(&work.folder("clone")).unwrap(), []);
        // Nor does its answer reach the repository it names.
        work.branch("clone", "two");
        work.store().say(&work.folder("clone"), true).unwrap();
        work.branch("project", "two");
        assert_eq!(work.status("project"), TrustStatus::New);
    }

    #[test]
    fn a_projects_rules_hold_in_every_listed_worktree() {
        let work = worktrees();
        let bound = rule(
            json!({"kind": "command_exact", "command": "make", "effect": "allow",
            "folder": work.path("w")}),
        );
        let store = work.store();
        assert!(store.keep(&work.folder("w"), &fetch_page()).unwrap());
        assert!(store.keep(&work.folder("w"), &bound).unwrap());
        // Kept once, from whichever worktree.
        assert!(!store.keep(&work.folder("v"), &fetch_page()).unwrap());
        for (name, rules) in [("project", 1), ("v", 1), ("w", 2)] {
            assert_eq!(store.kept(&work.folder(name)).len(), rules, "{name}");
        }
        assert!(store.drop_rule(&work.folder("v"), &fetch_page()).unwrap());
        assert_eq!(store.rules(&work.folder("project")).unwrap(), []);
        assert_eq!(store.kept(&work.folder("w")), [bound.to_json()]);
    }

    #[test]
    fn trust_does_not_reach_a_folder_inside_or_around() {
        let work = work();
        work.store().say(&work.folder("project"), true).unwrap();
        assert_eq!(work.status("project/inner"), TrustStatus::New);
        assert_eq!(work.status("."), TrustStatus::Impossible);
    }

    #[test]
    fn a_moved_folder_is_new_and_one_put_in_its_place_is_replaced() {
        let work = work();
        let nothing = work.content("project/inner");
        let folder = work.folder("project");
        let allow = fetch_page();
        work.store().say(&folder, true).unwrap();
        assert!(work.store().keep(&folder, &allow).unwrap());
        std::fs::rename(work.path("project"), work.path("moved")).unwrap();
        assert_eq!(work.status("moved"), TrustStatus::New);
        assert_eq!(work.store().rules(&work.folder("moved")).unwrap(), []);
        // The handle opened before the move.
        assert_eq!(
            work.store().status(&folder, &nothing).unwrap(),
            TrustStatus::New
        );
        assert!(work.store().say(&folder, true).is_err());
        std::fs::create_dir(work.path("project")).unwrap();
        // Windows may give a new folder the creation time of the one that had its name just before.
        #[cfg(unix)]
        {
            assert_eq!(work.status("project"), TrustStatus::New);
            let new = work.folder("project");
            assert_eq!(work.store().rules(&new).unwrap(), []);
            work.store().say(&new, true).unwrap();
            assert_eq!(work.status("project"), TrustStatus::Trusted);
            assert_eq!(work.store().rules(&new).unwrap(), []);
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
    fn what_cannot_be_read_trusts_nothing_and_drops_no_rule_in_silence() {
        let work = work();
        let folder = work.folder("project");
        work.store().say(&folder, true).unwrap();
        work.store().keep(&folder, &fetch_page()).unwrap();
        let change = |sql: &str| {
            let conn = rusqlite::Connection::open(work.file()).unwrap();
            assert_eq!(conn.execute(sql, []).unwrap(), 1);
        };
        change("UPDATE ui_trusted_folders SET decision='yes'");
        assert_eq!(work.status("project"), TrustStatus::New);
        // It reads as a rule, and lacks what its kind needs.
        change("UPDATE ui_project_rules SET rule_json=json_remove(rule_json, '$.tool')");
        assert!(work.store().rules(&folder).is_err());
        // one that reads as a rule and lacks what its kind needs
        for bad in ["{", "{}", r#"{"kind": "newer"}"#] {
            change(&format!("UPDATE ui_project_rules SET rule_json='{bad}'"));
            assert!(work.store().rules(&folder).is_err(), "{bad}");
        }
    }

    /// `link` leads to the folder `to`: a symbolic link, on Windows a junction, which needs no rights.
    fn link_folder(to: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .args([link, to])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    #[test]
    fn a_folder_that_holds_the_store_is_not_trusted() {
        let work = work();
        let folder = work.folder("project");
        let within = |path: &Path| {
            let store = Arc::new(SessionStore::open(path).unwrap());
            FolderStore::new(store, "ish".into())
        };
        // Through a link, too.
        link_folder(&work.path("project"), &work.path("alias"));
        for path in ["project/new/deep/s.db", "alias/s.db"] {
            let store = within(&work.path(path));
            let content = content(&folder).unwrap();
            let status = store.status(&folder, &content);
            assert_eq!(status, Ok(TrustStatus::Impossible));
            assert!(store
                .say(&folder, true)
                .unwrap_err()
                .contains("ish's own data"));
            assert_eq!(store.rules(&folder), Ok(vec![]));
            assert!(store.keep(&folder, &fetch_page()).is_err());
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
        assert!(work.store().keep(&folder, &allow).unwrap());
        assert!(!work.store().keep(&folder, &allow).unwrap());
        assert!(work.store().keep(&folder, &deny).unwrap());
        // A kept rule is no trust, and an answer keeps the rules.
        assert_eq!(work.status("project"), TrustStatus::New);
        work.store().say(&folder, true).unwrap();
        let (allow, deny) = (&allow, &deny);
        let mut kept = work.store().kept(&folder);
        kept.sort_by_key(|rule| rule["effect"].to_string());
        assert_eq!(kept, [allow.to_json(), deny.to_json()]);
        assert_eq!(work.store().kept(&work.folder("project/inner")).len(), 0);
        assert!(work.store().drop_rule(&folder, allow).unwrap());
        assert!(!work.store().drop_rule(&folder, allow).unwrap());
        for refused in [
            rule(json!({"kind": "tool", "tool": "fetch_page", "effect": "ask"})),
            rule(json!({"kind": "tool", "tool": "bash", "effect": "reject"})),
            // Fine in the user's own file, but a folder's rule stays in the folder.
            rule(json!({"kind": "edit", "path": "/etc", "effect": "allow"})),
            rule(
                json!({"kind": "command_exact", "command": "make", "folder": work.path("elsewhere"), "effect": "allow"}),
            ),
            // Kept for good, a command would run outside the sandbox for good.
            rule(
                json!({"kind": "command_prefix", "words": ["mytool"], "effect": "allow", "unconfined": true, "folder": folder.path()}),
            ),
        ] {
            assert!(work.store().keep(&folder, &refused).is_err(), "{refused:?}");
        }
        assert_eq!(work.store().kept(&folder), [deny.to_json()]);
    }

    #[test]
    fn a_folder_keeps_a_bounded_number_of_rules() {
        let work = work();
        let folder = work.folder("project");
        let numbered =
            |n: usize| rule(json!({"kind": "tool", "tool": format!("t{n}"), "effect": "allow"}));
        let store = work.store();
        let many: Vec<events::Rule> = (1..=MAX_FOLDER_RULES)
            .map(|n| store.as_kept(&folder, &numbered(n)).unwrap())
            .collect();
        // All or none.
        let one_more = [&many[..], &[store.as_kept(&folder, &numbered(0)).unwrap()]].concat();
        assert!(store.adding(&folder, &one_more).is_err());
        assert_eq!(store.rules(&folder), Ok(vec![]));
        let (new, write) = store.adding(&folder, &many).unwrap();
        assert_eq!(new, many);
        assert_eq!(store.write(&write), Ok(true));
        // Made for what was kept before: refused whole.
        assert_eq!(store.write(&write), Ok(false));
        assert!(store.keep(&folder, &numbered(0)).is_err());
        assert_eq!(store.keep(&folder, &numbered(7)), Ok(false));
        assert!(store.drop_rule(&folder, &numbered(7)).unwrap());
        assert!(store.keep(&folder, &numbered(0)).unwrap());
    }

    /// The oldest answers go, and with them only what they said yes or no to.
    #[test]
    fn a_folder_keeps_a_bounded_number_of_answers() {
        let work = work();
        let store = work.store();
        for n in 0..=crate::session::store::MAX_ANSWERS {
            work.settings(&json!({"models": [format!("m{n}")]}).to_string());
            store.say(&work.folder("project"), true).unwrap();
        }
        assert_eq!(work.status("project"), TrustStatus::Trusted);
        let conn = rusqlite::Connection::open(work.file()).unwrap();
        let count = "SELECT COUNT(*) FROM ui_trusted_folders";
        let kept: i64 = conn.query_row(count, [], |row| row.get(0)).unwrap();
        assert_eq!(kept, crate::session::store::MAX_ANSWERS);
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
        // Two answers about one folder at once: each is stored whole, and one of them holds.
        let one = &folders[0];
        for _ in 0..20 {
            std::thread::scope(|scope| {
                for trusted in [true, false] {
                    let work = &work;
                    scope.spawn(move || work.store().say(one, trusted).unwrap());
                }
            });
            let status = work.store().status(one, &nothing).unwrap();
            assert!(
                matches!(status, TrustStatus::Trusted | TrustStatus::Declined),
                "{status:?}"
            );
            // and the next answer holds over both
            work.store().say(one, true).unwrap();
            let status = work.store().status(one, &nothing).unwrap();
            assert_eq!(status, TrustStatus::Trusted);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_store_opened_by_its_uri_is_the_file_it_names() {
        let work = work();
        let uri = format!("file:{}?mode=rwc", work.file().display());
        let store = Arc::new(SessionStore::open(Path::new(&uri)).unwrap());
        assert_eq!(store.path(), Some(work.file().as_path()));
        let copies = work.path("data/ish/sessions.db.copies");
        assert_eq!(store.copies(), Some(copies));
        let folders = FolderStore::new(store, "ish".into());
        assert!(!folders.lies_in(&work.folder("project")).unwrap());
        assert!(folders.lies_in(&work.folder("data")).unwrap());
        let memory = SessionStore::open(Path::new("file::memory:")).unwrap();
        assert_eq!(memory.path(), None);
    }

    #[test]
    fn a_rule_about_an_applications_function_is_found_by_its_application_only() {
        let work = work();
        let folder = work.folder("project");
        let of = |agent: &str| {
            let store = Arc::new(SessionStore::open(&work.file()).unwrap());
            FolderStore::new(store, agent.into())
        };
        let function = rule(json!({"kind": "app_tool", "tool": "deploy", "effect": "allow"}));
        let command = rule(json!({"kind": "command_prefix", "words": ["ls"], "effect": "allow"}));
        of("one").keep(&folder, &function).unwrap();
        of("one").keep(&folder, &command).unwrap();
        let kinds = |agent: &str| {
            let kept = of(agent).stored_rules(&folder).unwrap();
            let kinds = kept.iter().map(|rule| rule.kind);
            (kinds.collect::<Vec<_>>(), kept)
        };
        assert_eq!(
            kinds("one").0,
            [events::RuleKind::CommandPrefix, events::RuleKind::AppTool]
        );
        // a command is the same whoever's session asks to run it
        assert_eq!(kinds("another").0, [events::RuleKind::CommandPrefix]);
        // the same answer of another application is a rule of its own, and each can be taken out
        of("another").keep(&folder, &function).unwrap();
        let (_, theirs) = kinds("another");
        let (_, ours) = kinds("one");
        assert_ne!(theirs[1].rule_id, ours[1].rule_id);
        let gone = of("another").removing(&folder, &theirs[1].rule_id).unwrap();
        assert!(of("another").write(&gone).unwrap());
        assert_eq!(kinds("another").0, [events::RuleKind::CommandPrefix]);
        assert_eq!(kinds("one").0.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_named_like_an_applications_key_has_its_rules_to_itself() {
        let work = work();
        let project = work.folder("project");
        let key = work.store().project_of(&project).unwrap();
        // the folder whose own key starts as the key of an agent's functions does
        let identity = key.rsplit_once('#').unwrap().1;
        let spelled = format!("project#{identity}\nx");
        std::fs::create_dir(work.path(&spelled)).unwrap();
        let other = work.folder(&spelled);
        let command = rule(json!({"kind": "command_prefix", "words": ["ls"], "effect": "allow"}));
        work.store().keep(&other, &command).unwrap();
        let identity = other.identity();
        let agent = format!("x#{:x}-{:x}", identity.file_id, identity.created_ns);
        let store = Arc::new(SessionStore::open(&work.file()).unwrap());
        let kept = FolderStore::new(store, agent).stored_rules(&project);
        let kept = kept.unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(work.store().stored_rules(&other).unwrap().len(), 1);
    }
}

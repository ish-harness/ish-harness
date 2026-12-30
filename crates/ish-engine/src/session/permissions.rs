//! The session operations about permission rules, the trust of folders, and the folders themselves.

use super::rules::RuleSource;
use super::store::{FolderWrite, SessionState, SessionStore};
use super::trust::FolderStore;
use super::{in_force, info, Session, SessionHost};
use crate::settings::ContentHash;
use ish_caps::workspace::Folder;
use ish_data_plane::events::{
    kind, payload, rfc3339, warning_code, FolderTrust, FoldersChanged, FoldersView, ItemKind, Rule,
    RuleChange, RulesChanged, SetTrust, TrustDecision, TrustState, UiError, Warning,
};
use ish_data_plane::paths::canonicalize;
use std::path::Path;

/// The most folders added to a session's working folder.
const MAX_ADDED_FOLDERS: usize = 16;

pub(super) fn trust_refusal() -> UiError {
    UiError::forbidden(
        "allow_stdio_mcp_servers",
        "the clients of this server do not change which folders are trusted; the host of this server allows it with \
         the server option allow_stdio_mcp_servers",
    )
}

pub(super) fn project_rule_refusal() -> UiError {
    UiError::forbidden(
        "allow_stdio_mcp_servers",
        "the clients of this server do not keep or remove rules of a project; the host of this server allows it with \
         the server option allow_stdio_mcp_servers",
    )
}

/// Whether two texts name one folder.
fn same_folder(a: &str, b: &str) -> bool {
    a == b
        || canonicalize(Path::new(a))
            .is_ok_and(|a| canonicalize(Path::new(b)).is_ok_and(|b| a == b))
}

/// `path` as it is kept: an existing folder's own path.
fn folder_to_add(path: &str) -> Result<String, UiError> {
    if !Path::new(path).is_absolute() {
        return Err(UiError::invalid_argument(
            "an added folder must be an absolute path",
        ));
    }
    let folder = Folder::open(Path::new(path)).map_err(UiError::invalid_argument)?;
    let text = folder.path().to_str().map(str::to_string);
    text.ok_or_else(|| {
        UiError::invalid_argument("a folder whose path is not Unicode cannot be added")
    })
}

/// Whether `path` lies in one of `folders`.
fn lies_in_one<'a>(path: &str, folders: impl IntoIterator<Item = &'a String>) -> bool {
    let mut known = folders.into_iter();
    known.any(|known| canonicalize(Path::new(known)).is_ok_and(|k| Path::new(path).starts_with(k)))
}

fn too_many() -> UiError {
    UiError::invalid_argument(format!(
        "at most {MAX_ADDED_FOLDERS} folders can be added to a session"
    ))
}

/// The folders named at a start or a load, as they are kept.
pub(super) fn added_folders(
    cwd: Option<&str>,
    named: Option<&[String]>,
) -> Result<Vec<String>, UiError> {
    let cwd = cwd.map(str::to_string);
    let mut folders = Vec::new();
    for path in named.unwrap_or_default() {
        let path = folder_to_add(path)?;
        if !lies_in_one(&path, cwd.iter().chain(&folders)) {
            folders.push(path);
        }
    }
    check_count(&folders)?;
    Ok(folders)
}

pub(super) fn check_count(folders: &[String]) -> Result<(), UiError> {
    match folders.len() > MAX_ADDED_FOLDERS {
        true => Err(too_many()),
        false => Ok(()),
    }
}

/// What `trust`, an answer about the folder shown as `seen`, changes: `None` when it holds already. The one place an
/// answer is checked in, whoever gives it.
fn answer_to_store(
    seen: &FolderTrust,
    trust: &SetTrust,
    store: &FolderStore,
) -> Result<Option<(FolderWrite, TrustState)>, UiError> {
    if let Some(why) = &seen.error {
        return Err(UiError::invalid_request(why.clone()));
    }
    if seen.content_hash.as_deref() != Some(trust.content_hash.as_str()) {
        return Err(UiError::conflict(
            "the folder's settings are not the ones that were shown; look at them again",
        ));
    }
    let state = match trust.decision {
        TrustDecision::Trusted => TrustState::Trusted,
        TrustDecision::Declined => TrustState::Declined,
    };
    if seen.state == state {
        return Ok(None);
    }
    let folder = Folder::open(Path::new(&seen.path)).map_err(UiError::conflict)?;
    let shown = ContentHash(trust.content_hash.clone());
    let write = store.answering(&folder, &shown, trust.decision);
    Ok(Some((write.map_err(UiError::conflict)?, state)))
}

/// The trust of a folder without a session, for a terminal: the answers are those every session goes by, also one that
/// is open.
impl SessionHost {
    fn answers(&self) -> FolderStore {
        FolderStore::new(self.store().clone(), self.factory().rules_owner())
    }

    /// `session.trust` of the one folder `path`.
    pub fn folder_trust(&self, path: &Path) -> Result<FolderTrust, UiError> {
        let folder = Folder::open(path).map_err(UiError::invalid_argument)?;
        let mut secrets = self.factory().secret_env_names();
        secrets.extend(self.factory().auth_env_names());
        crate::settings::resolve::trust_of(&folder, &self.answers(), &secrets)
            .map_err(UiError::invalid_request)
    }

    /// `session.set_trust` for the one folder it names.
    pub fn set_folder_trust(&self, trust: &SetTrust) -> Result<FolderTrust, UiError> {
        let path = Path::new(&trust.path);
        let store = self.answers();
        let change = answer_to_store(&self.folder_trust(path)?, trust, &store)?;
        if let Some((write, _)) = change {
            store.write(&write).map_err(UiError::invalid_request)?;
        }
        self.folder_trust(path)
    }

    /// Take back every answer about the project of `path`, whichever settings it was about.
    pub fn forget_folder_trust(&self, path: &Path) -> Result<FolderTrust, UiError> {
        let folder = Folder::open(path).map_err(UiError::invalid_argument)?;
        let store = self.answers();
        let write = store.forgetting(&folder);
        store
            .write(&write.map_err(UiError::invalid_request)?)
            .map_err(UiError::invalid_request)?;
        self.folder_trust(path)
    }
}

impl Session {
    /// Those of answers, then the projects', then the settings files'.
    pub(super) fn listed_rules(&self) -> Result<Vec<Rule>, UiError> {
        let read = self.latest_settings()?;
        let mut rules = self.state.lock().rules.clone();
        let store = self.folder_store();
        for folder in read.folders.iter().flat_map(|folders| folders.iter()) {
            let kept = store.stored_rules(folder);
            rules.extend(kept.map_err(UiError::invalid_request)?);
        }
        let now = rfc3339(SessionStore::now_ms());
        let of_files = read.file_rules(&store);
        rules.extend(of_files.iter().map(|rule| rule.to_wire(now.clone())));
        Ok(rules)
    }

    pub(super) fn drop_rule(&self, rule_id: &str, may_trust: bool) -> Result<(), UiError> {
        let missing = || UiError::item_not_found(ItemKind::Rule, rule_id);
        let removed = |rule: Rule| {
            let change = RulesChanged {
                change: RuleChange::Removed,
                rule,
            };
            (kind::RULES_CHANGED.to_string(), payload(&change))
        };
        let (found, _) = self.commit::<_, UiError>(|state, events| {
            let at = state.rules.iter().position(|rule| rule.rule_id == rule_id);
            events.extend(at.map(|at| removed(state.rules.remove(at))));
            Ok(at.is_some())
        })?;
        if found {
            return Ok(());
        }
        let read = self.latest_settings()?;
        let store = self.folder_store();
        for folder in read.folders.iter().flat_map(|folders| folders.iter()) {
            let kept = store.stored_rules(folder);
            let kept = kept.map_err(UiError::invalid_request)?;
            if let Some(rule) = kept.into_iter().find(|rule| rule.rule_id == rule_id) {
                if !may_trust {
                    return Err(project_rule_refusal());
                }
                let write = store.removing(folder, rule_id);
                let write = write.map_err(UiError::invalid_request)?;
                // (`false`: another session just did)
                return match self.commit_folder(&write, vec![removed(rule)])? {
                    true => Ok(()),
                    false => Err(missing()),
                };
            }
        }
        let of_files = read.file_rules(&store);
        let Some(rule) = of_files.iter().find(|rule| rule.id() == rule_id) else {
            return Err(missing());
        };
        let file = match &rule.source {
            RuleSource::Project(folder) => folder.join(crate::settings::PROJECT_FILE),
            _ => self.settings_path(),
        };
        Err(UiError::invalid_request(format!(
            "the rule is in the settings file '{}'; take it out there",
            file.display()
        )))
    }

    pub(super) fn folder_trust(&self) -> Result<Vec<FolderTrust>, UiError> {
        if self.is_closed() {
            return Ok(Vec::new());
        }
        Ok(self.read_settings()?.trust())
    }

    pub(super) fn answer_trust(&self, trust: &SetTrust) -> Result<FolderTrust, UiError> {
        if !self.state.lock().options.settings_files {
            return Err(UiError::invalid_request(
                "this session reads no settings files (option `settings_files` is off)",
            ));
        }
        let read = self.read_settings()?;
        let view = |read: &super::in_force::InForce| {
            let mut views = read.trust().into_iter();
            views.find(|view| same_folder(&view.path, &trust.path))
        };
        let missing = || UiError::item_not_found(ItemKind::Folder, &trust.path);
        let seen = view(&read).ok_or_else(missing)?;
        let Some((write, state)) = answer_to_store(&seen, trust, &self.folder_store())? else {
            return Ok(seen);
        };
        self.commit_trust(&write, FolderTrust { state, ..seen })?;
        view(&*self.read_settings()?).ok_or_else(missing)
    }

    fn folders_view(&self, state: &SessionState) -> FoldersView {
        info::folders_view(&self.factory().files(), &self.id, state)
    }

    /// The folders after a change, in its event.
    fn folders_changed(
        &self,
        state: &SessionState,
        excluded: Vec<String>,
    ) -> (String, serde_json::Value) {
        let change = FoldersChanged {
            folders: self.folders_view(state),
            excluded,
        };
        (kind::FOLDERS_CHANGED.to_string(), payload(&change))
    }

    pub(super) fn add_workspace_folder(&self, path: &str) -> Result<FoldersView, UiError> {
        let path = folder_to_add(path)?;
        let (view, added) = self
            .commit::<_, UiError>(|state, events| {
                let added = in_force::present_folders(&state.folders);
                if lies_in_one(&path, state.cwd.iter().chain(&added)) {
                    return Ok((self.folders_view(state), false));
                }
                if state.folders.len() >= MAX_ADDED_FOLDERS {
                    return Err(too_many());
                }
                state.folders.push(path);
                events.push(self.folders_changed(state, self.own_files_in(state)));
                Ok((self.folders_view(state), true))
            })?
            .0;
        if added {
            self.after_folder_change();
        }
        Ok(view)
    }

    pub(super) fn remove_workspace_folder(&self, path: &str) -> Result<FoldersView, UiError> {
        let (view, _) = self.commit::<_, UiError>(|state, events| {
            let Some(at) = state.folders.iter().position(|f| same_folder(f, path)) else {
                return Err(match &state.cwd {
                    Some(cwd) if same_folder(cwd, path) => {
                        UiError::invalid_argument("the session's working folder cannot be removed")
                    }
                    _ => UiError::item_not_found(ItemKind::Folder, path),
                });
            };
            state.folders.remove(at);
            events.push(self.folders_changed(state, self.own_files_in(state)));
            Ok(self.folders_view(state))
        })?;
        self.after_folder_change();
        Ok(view)
    }

    /// What follows from a stored change of the folders. The change stands, so a failure is told, not returned.
    fn after_folder_change(&self) {
        if let Err(error) = self.read_settings() {
            let warning = Warning::new(
                warning_code::SETTINGS_FILE_INVALID,
                format!(
                    "The folders are changed, but the settings cannot be read: {}",
                    error.message
                ),
            );
            self.emit(kind::WARNING, payload(&warning));
        }
        self.sandbox_changed();
        // (A folder's skills are commands.)
        self.announce_commands();
    }
}

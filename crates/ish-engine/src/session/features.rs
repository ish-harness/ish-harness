//! The features a session has on or off from its next turn on: `planner`, `subagents` and `skills`. What they are called,
//! how a session's values are read and what an agent over a folder gets for each is here once, for the sessions of
//! `ish code`, of an SDK's agent and of ish-server. An agent lists only those it can serve.

use super::commands::{SkillInfo, WorkspaceCommands};
use super::ConfigOption;
use crate::presets::{skill_warnings, workspace_subagents, WORKSPACE_SKILL_FOLDERS};
use crate::types::Warning;
use crate::{ModelBackend, PlanState, RunnerConfig, ToolBackend};
use ish_context::SkillCatalog;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub(crate) const SKILLS: &str = "skills";

/// The skills an agent over a folder may have active at once.
pub const MAX_ACTIVE_SKILLS: usize = 8;

/// Each feature: whether it is on, or `None` where the agent cannot serve it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    pub planner: Option<bool>,
    pub subagents: Option<bool>,
    pub skills: Option<bool>,
}

impl Features {
    /// The options of a session whose agent has these. One that is not served is not listed.
    pub fn options(self) -> Vec<ConfigOption> {
        let option = |key: &str, name: &str, description: &str, on: Option<bool>| {
            Some(ConfigOption {
                key: key.into(),
                name: name.into(),
                description: description.into(),
                value_type: "bool".into(),
                value: json!(on?),
                allowed_values: Vec::new(),
                category: None,
            })
        };
        let options = [
            option(
                "planner",
                "Planner",
                "The agent keeps a task list",
                self.planner,
            ),
            option(
                "subagents",
                "Subagents",
                "The agent can give work to subagents",
                self.subagents,
            ),
            option(
                SKILLS,
                "Skills",
                "The skills of the workspace are offered",
                self.skills,
            ),
        ];
        options.into_iter().flatten().collect()
    }

    /// These as the session's `config` sets them.
    pub fn set_by(self, config: &BTreeMap<String, Value>) -> Self {
        let set = |key: &str, on: Option<bool>| {
            on.map(|on| config.get(key).and_then(Value::as_bool).unwrap_or(on))
        };
        Self {
            planner: set("planner", self.planner),
            subagents: set("subagents", self.subagents),
            skills: set(SKILLS, self.skills),
        }
    }
}

/// `workspace`, whose skills are not offered.
pub(crate) struct WithoutSkills(pub Arc<dyn WorkspaceCommands>);

impl WorkspaceCommands for WithoutSkills {
    fn skills(&self) -> Vec<SkillInfo> {
        Vec::new()
    }
    fn context(&self) -> Vec<(String, Value)> {
        self.0.context()
    }
}

/// The skills of a workspace folder. A link in it is followed within the folder only.
pub fn workspace_skills(workspace: &Path) -> SkillCatalog {
    load_workspace_skills(workspace).0
}

/// [`workspace_skills`], with a warning for each skill that is left out.
pub fn load_workspace_skills(workspace: &Path) -> (SkillCatalog, Vec<Warning>) {
    let catalog = SkillCatalog::new();
    let mut diagnostics = Vec::new();
    for relative in WORKSPACE_SKILL_FOLDERS {
        let path = workspace.join(relative);
        if path.is_dir() {
            let (_, left_out) = catalog
                .add_search_path_within(&path.to_string_lossy(), &workspace.to_string_lossy());
            diagnostics.extend(left_out);
        }
    }
    (catalog, skill_warnings(&diagnostics))
}

/// The skills of every folder of a workspace, `cwd` first, each folder once. A skill is text like
/// any file the agent reads, so a folder's are used whether or not it is trusted. Of two of one
/// name the earlier folder's is kept: `cwd`'s, then that of the folder added first.
pub fn folders_skills(folders: &[std::path::PathBuf]) -> SkillCatalog {
    load_folders_skills(folders).0
}

/// [`folders_skills`], with a warning for each skill that is left out.
pub fn load_folders_skills(folders: &[std::path::PathBuf]) -> (SkillCatalog, Vec<Warning>) {
    let catalog = SkillCatalog::new();
    let mut warnings = Vec::new();
    for folder in distinct_folders(folders) {
        let (found, left_out) = load_workspace_skills(&folder);
        catalog.add_missing(&found);
        warnings.extend(left_out);
    }
    (catalog, warnings)
}

/// `folders`, without any that is an earlier one under another name.
pub fn distinct_folders(folders: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let folders = folders.iter().filter(|folder| {
        let folder = folder.canonicalize();
        folder.map_or(true, |folder| seen.insert(folder))
    });
    folders.cloned().collect()
}

/// The tool `task` with the children that read the workspace: each gets those of `child_tools`, all read-only.
pub fn workspace_children(
    model: &Arc<dyn ModelBackend>,
    child_tools: &[Arc<dyn ToolBackend>],
    config: &RunnerConfig,
) -> Result<Option<Arc<dyn ToolBackend>>, String> {
    let names: Vec<&str> = child_tools.iter().map(|tool| tool.name()).collect();
    let mut children = workspace_subagents();
    for child in children.as_array_mut().into_iter().flatten() {
        child["tools"] = json!(names);
    }
    crate::subagents::build_dispatch_tool(
        &children,
        model,
        child_tools,
        config,
        0,
        Vec::new(),
        3,
        false,
        0,
    )
}

/// The tool the agent keeps its task list with.
pub fn planner_tool(state: PlanState) -> Arc<dyn ToolBackend> {
    Arc::new(PlannerTool { state })
}

struct PlannerTool {
    state: PlanState,
}
#[async_trait::async_trait]
impl ToolBackend for PlannerTool {
    fn name(&self) -> &str {
        "update_plan"
    }
    fn description(&self) -> &str {
        "Create or update the execution plan"
    }
    fn schema_json(&self) -> Option<Value> {
        Some(crate::update_plan_tool_parameters_schema())
    }
    async fn call(&self, args: Value) -> Result<String, String> {
        let values = args
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.state.update_steps_from_values(&values);
        Ok(values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                format!(
                    "{}. [{}] {}",
                    i + 1,
                    v["status"].as_str().unwrap_or("pending"),
                    v["title"]
                        .as_str()
                        .or_else(|| v["description"].as_str())
                        .unwrap_or("Step")
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }
    fn read_only(&self) -> bool {
        false
    }
    fn own_tool(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_served_feature_is_listed_and_set() {
        let features = Features {
            planner: Some(true),
            subagents: None,
            skills: Some(false),
        };
        let listed: Vec<(String, Value)> = features
            .options()
            .into_iter()
            .map(|option| (option.key, option.value))
            .collect();
        let expected = [("planner", true), ("skills", false)];
        assert_eq!(
            listed,
            expected.map(|(key, on)| (key.to_string(), json!(on)))
        );
        let config = ["planner", "subagents", "skills"].map(|key| (key.to_string(), json!(true)));
        let mut config = BTreeMap::from(config);
        config.insert("planner".into(), json!(false));
        assert_eq!(
            features.set_by(&config),
            Features {
                planner: Some(false),
                subagents: None,
                skills: Some(true),
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_offers_no_skill_a_link_takes_from_outside_it() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let skill = |folder: std::path::PathBuf, name: &str| {
            std::fs::create_dir_all(&folder).unwrap();
            let text = format!("---\nname: {name}\n---\ntext");
            std::fs::write(folder.join("SKILL.md"), text).unwrap();
        };
        skill(workspace.join("library/near"), "near");
        skill(dir.path().join("elsewhere/far"), "far");
        let skills = workspace.join(".ish/skills");
        std::fs::create_dir_all(&skills).unwrap();
        std::os::unix::fs::symlink("../../library/near", skills.join("near")).unwrap();
        std::os::unix::fs::symlink("../../../elsewhere/far", skills.join("far")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", workspace.join("skills")).unwrap();
        let names: Vec<String> = workspace_skills(&workspace)
            .list()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["near"]);
        // What is left out is said, with its path and why.
        let warnings = load_folders_skills(std::slice::from_ref(&workspace)).1;
        let said: Vec<_> = warnings.iter().map(|w| w.message.as_str()).collect();
        assert_eq!(warnings.len(), 2, "{said:?}");
        for (path, warning) in [".ish/skills/far", "skills/far"].iter().zip(&warnings) {
            assert_eq!(warning.code, crate::presets::SKILL_NOT_LOADED);
            assert!(warning.message.contains(path), "{}", warning.message);
            assert!(warning.message.contains("leads out of"), "{said:?}");
        }
    }
}

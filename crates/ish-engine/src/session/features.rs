//! The features a session has on or off from its next turn on: `planner`, `subagents` and `skills`. What they are called,
//! how a session's values are read and what an agent over a folder gets for each is here once, for the sessions of
//! `ish code`, of an SDK's agent and of ish-server. An agent lists only those it can serve.

use super::commands::{SkillInfo, WorkspaceCommands};
use super::ConfigOption;
use crate::presets::{workspace_subagents, WORKSPACE_SKILL_FOLDERS};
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

/// The skills of a workspace folder.
pub fn workspace_skills(workspace: &Path) -> SkillCatalog {
    let catalog = SkillCatalog::new();
    for relative in WORKSPACE_SKILL_FOLDERS {
        let path = workspace.join(relative);
        if path.exists() {
            let _ = catalog.add_search_path(&path.to_string_lossy());
        }
    }
    catalog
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
}

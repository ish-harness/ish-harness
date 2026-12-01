use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

pub const DEFAULT_AGENT_SYSTEM_PROMPT: &str = "You are a helpful AI assistant.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub status: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PlanState {
    pub steps: Arc<RwLock<Vec<PlanStep>>>,
}

/// Returns the shared model-facing schema for the plan update operation.
pub fn update_plan_tool_parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "title": {"type": "string"},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        "notes": {"type": "string"}
                    },
                    "required": ["title"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["steps"],
        "additionalProperties": false
    })
}

/// Returns a Rust-operation tool descriptor bound to the given plan handle.
pub fn update_plan_tool_descriptor(handle: &str) -> Value {
    json!({
        "name": "update_plan",
        "operation": "plan.update",
        "result_text_field": "markdown",
        "description": "Create or update the structured execution plan to organize and track multi-step progress.",
        "parameters": update_plan_tool_parameters_schema(),
        "base_payload": {"handle": handle},
        "read_only": false,
        "parallel_safe": false,
        "mutates": true
    })
}

impl PlanState {
    pub fn new() -> Self {
        Self {
            steps: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn update_steps(&self, raw: Vec<(String, String, String, Option<String>)>) {
        let mut steps = self.steps.write();
        steps.clear();
        for (id, desc, status, note) in raw {
            steps.push(PlanStep {
                id,
                description: desc,
                status,
                note,
            });
        }
    }

    pub fn update_steps_from_values(&self, raw: &[serde_json::Value]) {
        let steps = raw
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let text = |keys: &[&str], fallback: String| {
                    keys.iter()
                        .find_map(|key| {
                            value
                                .get(*key)
                                .and_then(serde_json::Value::as_str)
                                .filter(|value| !value.is_empty())
                        })
                        .map(str::to_string)
                        .unwrap_or(fallback)
                };
                let status = text(&["status"], "pending".to_string());
                let status = if matches!(status.as_str(), "pending" | "in_progress" | "completed") {
                    status
                } else {
                    "pending".to_string()
                };
                PlanStep {
                    id: text(&["id", "step", "step_id"], (index + 1).to_string()),
                    description: text(
                        &["title", "description", "name", "task"],
                        format!("Step {}", index + 1),
                    ),
                    status,
                    note: ["notes", "details"]
                        .iter()
                        .find_map(|key| {
                            value
                                .get(*key)
                                .and_then(serde_json::Value::as_str)
                                .filter(|value| !value.is_empty())
                        })
                        .map(str::to_string),
                }
            })
            .collect();
        *self.steps.write() = steps;
    }

    pub fn steps(&self) -> Vec<PlanStep> {
        self.steps.read().clone()
    }

    pub fn to_markdown(&self) -> String {
        let steps = self.steps.read();
        let mut lines = Vec::new();
        for step in steps.iter() {
            let mark = match step.status.to_lowercase().as_str() {
                "completed" | "done" => "[x]",
                "in_progress" | "running" => "[/]",
                _ => "[ ]",
            };
            let status_tag = step.status.to_uppercase();
            let note = step
                .note
                .as_ref()
                .map(|note| format!(" ({note})"))
                .unwrap_or_default();
            lines.push(
                format!(
                    "- {} **#{}**: {} [{}]",
                    mark, step.id, step.description, status_tag
                ) + &note,
            );
        }
        lines.join("\n")
    }
}

pub fn assemble_system_prompt(
    base: &str,
    subagents: &[(String, String)],
    shared_context: &[(String, String)],
    plan_block: Option<&str>,
) -> String {
    let mut out = if base.is_empty() {
        DEFAULT_AGENT_SYSTEM_PROMPT.to_string()
    } else {
        base.to_string()
    };
    if !subagents.is_empty() {
        out.push_str("\n\n### Available Subagents\nDelegate to subagents using the `task` tool:");
        for (name, desc) in subagents {
            out.push_str(&format!("\n- `{}`: {}", name, desc));
        }
    }
    if !shared_context.is_empty() {
        for (key, value) in shared_context {
            out.push_str(&format!("\n\n### Shared Context: `{}`\n{}", key, value));
        }
    }
    if let Some(plan_block) = plan_block {
        out.push_str("\n\n");
        out.push_str(plan_block);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{update_plan_tool_descriptor, update_plan_tool_parameters_schema, PlanState};
    use serde_json::json;

    #[test]
    fn update_steps_from_values_normalizes_fallbacks_and_status() {
        let plan = PlanState::new();
        plan.update_steps_from_values(&[
            json!({"title": "Inspect", "status": "completed", "notes": "done"}),
            json!({"step_id": "custom", "task": "Implement", "status": "blocked", "details": "follow up"}),
            json!({"name": "", "description": "Validate", "status": "in_progress"}),
        ]);

        let steps = plan.steps();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].id, "1");
        assert_eq!(steps[0].description, "Inspect");
        assert_eq!(steps[0].status, "completed");
        assert_eq!(steps[0].note.as_deref(), Some("done"));
        assert_eq!(steps[1].id, "custom");
        assert_eq!(steps[1].description, "Implement");
        assert_eq!(steps[1].status, "pending");
        assert_eq!(steps[1].note.as_deref(), Some("follow up"));
        assert_eq!(steps[2].id, "3");
        assert_eq!(steps[2].description, "Validate");
        assert_eq!(steps[2].status, "in_progress");
        assert_eq!(steps[2].note, None);
    }

    #[test]
    fn plan_update_tool_schema_and_binding_are_shared() {
        let schema = update_plan_tool_parameters_schema();
        assert_eq!(schema["required"], json!(["steps"]));
        assert_eq!(
            schema["properties"]["steps"]["items"]["required"],
            json!(["title"])
        );

        let tool = update_plan_tool_descriptor("plan_test");
        assert_eq!(tool["operation"], "plan.update");
        assert_eq!(tool["base_payload"]["handle"], "plan_test");
        assert_eq!(tool["parameters"], schema);
    }
}

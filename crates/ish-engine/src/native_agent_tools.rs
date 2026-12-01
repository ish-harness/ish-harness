//! Native adapters that mount Rust-owned context, memory, and skill catalogs
//! as model-callable tools on a [`CoreRunner`](crate::CoreRunner).
//!
//! Tool names, parameter schemas, mutation flags, and text-result projection
//! follow the descriptors returned by the shared FFI `*.agent_tools`
//! operations. This lets native Rust callers attach the same capabilities
//! without routing each invocation back through the C ABI.

use std::sync::Arc;

use async_trait::async_trait;
use ish_context::{ContextStore, MemoryStore, SkillCatalog};
use serde_json::{json, Value};

use crate::ToolBackend;

/// Create the standard context and progressive Blackboard tools for a Rust
/// agent. The returned tools own shared clones of `context`.
///
/// Artifact file tools are omitted because this constructor has no artifact
/// storage directory. Use an application-owned tool for files when required.
pub fn context_agent_tools(
    context: ContextStore,
    agent_name: impl Into<String>,
) -> Vec<Arc<dyn ToolBackend>> {
    let agent_name = agent_name.into();
    ContextStore::agent_tool_specs(false)
        .into_iter()
        .filter_map(|descriptor| {
            let name = descriptor.get("name")?.as_str()?.to_owned();
            let description = descriptor
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let schema = descriptor.get("parameters")?.clone();
            Some(Arc::new(ContextAgentTool {
                context: context.clone(),
                agent_name: agent_name.clone(),
                name,
                description,
                schema,
                read_only: descriptor
                    .get("read_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                mutates: descriptor
                    .get("mutates")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                parallel_safe: descriptor
                    .get("parallel_safe")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }) as Arc<dyn ToolBackend>)
        })
        .collect()
}

/// Create Rust-native `recall_memory` and `persist_memory` tools.
///
/// Memory search returns the same formatted text as the FFI descriptor's
/// `result_text_field: "text"`; saving returns the compact JSON result used by
/// the FFI operation when no result text field is declared.
pub fn memory_agent_tools(memory: MemoryStore) -> Vec<Arc<dyn ToolBackend>> {
    vec![
        Arc::new(MemoryAgentTool {
            memory: memory.clone(),
            name: "recall_memory",
            description: "Search relevant saved memories",
            schema: json!({
                "type":"object",
                "properties": {
                    "query":{"type":"string"},
                    "scope":{"type":"string"}
                },
                "required":["query"]
            }),
            read_only: true,
        }),
        Arc::new(MemoryAgentTool {
            memory,
            name: "persist_memory",
            description: "Save a memory for later use",
            schema: json!({
                "type":"object",
                "properties": {
                    "key":{"type":"string"},
                    "content":{"type":"string"},
                    "scope":{"type":"string"}
                },
                "required":["key","content"]
            }),
            read_only: false,
        }),
    ]
}

/// Create Rust-native progressive skill search, read, and activation tools.
///
/// `max_active` applies to each activation just as the shared FFI descriptor's
/// base payload does. Search and read return compact JSON result objects; the
/// activation tool returns only the activated skill content, matching its
/// `result_text_field: "content"` descriptor.
pub fn skill_agent_tools(
    catalog: SkillCatalog,
    max_active: Option<usize>,
) -> Vec<Arc<dyn ToolBackend>> {
    vec![
        Arc::new(SkillAgentTool {
            catalog: catalog.clone(),
            max_active,
            kind: SkillToolKind::Search,
        }),
        Arc::new(SkillAgentTool {
            catalog: catalog.clone(),
            max_active,
            kind: SkillToolKind::Read,
        }),
        Arc::new(SkillAgentTool {
            catalog,
            max_active,
            kind: SkillToolKind::Activate,
        }),
    ]
}

struct ContextAgentTool {
    context: ContextStore,
    agent_name: String,
    name: String,
    description: String,
    schema: Value,
    read_only: bool,
    mutates: bool,
    parallel_safe: bool,
}

#[async_trait]
impl ToolBackend for ContextAgentTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        Ok(if self.name == "blackboard" {
            self.context.blackboard_action(&arguments, &self.agent_name)
        } else {
            self.context
                .context_tool_action(&self.name, &arguments, &self.agent_name)
        })
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn mutates(&self) -> bool {
        self.mutates
    }

    fn parallel_safe(&self) -> bool {
        self.parallel_safe
    }
}

struct MemoryAgentTool {
    memory: MemoryStore,
    name: &'static str,
    description: &'static str,
    schema: Value,
    read_only: bool,
}

#[async_trait]
impl ToolBackend for MemoryAgentTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let scope = arguments.get("scope").and_then(Value::as_str);
        match self.name {
            "recall_memory" => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "query must be a string".to_string())?;
                Ok(self.memory.recall_formatted(query, scope))
            }
            "persist_memory" => {
                let key = arguments
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "key must be a string".to_string())?;
                let content = arguments
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "content must be a string".to_string())?;
                self.memory.store(
                    scope.unwrap_or_else(|| self.memory.default_scope()),
                    key,
                    content,
                );
                Ok(json!({"ok": true}).to_string())
            }
            _ => Err(format!("Unknown memory tool '{}'.", self.name)),
        }
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn mutates(&self) -> bool {
        !self.read_only
    }

    fn parallel_safe(&self) -> bool {
        self.read_only
    }
}

#[derive(Clone, Copy)]
enum SkillToolKind {
    Search,
    Read,
    Activate,
}

struct SkillAgentTool {
    catalog: SkillCatalog,
    max_active: Option<usize>,
    kind: SkillToolKind,
}

impl SkillAgentTool {
    fn name(&self) -> &'static str {
        match self.kind {
            SkillToolKind::Search => "search_skills",
            SkillToolKind::Read => "read_skill",
            SkillToolKind::Activate => "activate_skill",
        }
    }

    fn description(&self) -> &'static str {
        match self.kind {
            SkillToolKind::Search => "Search skills by keyword",
            SkillToolKind::Read => "Read skill instructions by name",
            SkillToolKind::Activate => {
                "Activate a skill and return its instructions. Use read_skill for reference files."
            }
        }
    }

    fn schema(&self) -> Value {
        match self.kind {
            SkillToolKind::Search => json!({
                "type":"object",
                "properties": {
                    "query":{"type":"string"},
                    "limit":{"type":"integer","minimum":1}
                },
                "required":["query"]
            }),
            SkillToolKind::Read => json!({
                "type":"object",
                "properties": {
                    "name":{"type":"string"},
                    "file_path":{"type":"string","description":"Optional relative path to a listed reference file"}
                },
                "required":["name"],
                "additionalProperties":false
            }),
            SkillToolKind::Activate => json!({
                "type":"object",
                "properties":{"name":{"type":"string"}},
                "required":["name"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        !matches!(self.kind, SkillToolKind::Activate)
    }
}

#[async_trait]
impl ToolBackend for SkillAgentTool {
    fn name(&self) -> &str {
        self.name()
    }

    fn description(&self) -> &str {
        self.description()
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.schema())
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        match self.kind {
            SkillToolKind::Search => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "query must be a string".to_string())?;
                let limit = optional_positive_usize(&arguments, "limit", 10)?;
                Ok(json!({"skills": self.catalog.search(query, limit)}).to_string())
            }
            SkillToolKind::Read => {
                let name = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "name must be a string".to_string())?;
                let content = match arguments.get("file_path").and_then(Value::as_str) {
                    Some(path) => Some(self.catalog.get_reference(name, path)?),
                    None => self.catalog.get(name),
                };
                if arguments.get("file_path").and_then(Value::as_str).is_some() {
                    Ok(json!({"content": content}).to_string())
                } else {
                    Ok(json!({
                        "content": content,
                        "references": self.catalog.list_references(name),
                    })
                    .to_string())
                }
            }
            SkillToolKind::Activate => {
                let name = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "name must be a string".to_string())?;
                self.catalog
                    .activate(name, self.max_active)
                    .map(|activation| activation.content)
                    .ok_or_else(|| format!("Skill '{name}' not found"))
            }
        }
    }

    fn read_only(&self) -> bool {
        self.read_only()
    }

    fn mutates(&self) -> bool {
        !self.read_only()
    }

    fn parallel_safe(&self) -> bool {
        self.read_only()
    }
}

fn optional_positive_usize(arguments: &Value, key: &str, default: usize) -> Result<usize, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|value| *value > 0 && *value <= usize::MAX as u64)
            .map(|value| value as usize)
            .ok_or_else(|| format!("{key} must be a positive integer")),
        _ => Err(format!("{key} must be a positive integer")),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use ish_context::{ContextStore, MemoryStore, SkillCatalog};
    use serde_json::{json, Value};

    use crate::{context_agent_tools, memory_agent_tools, skill_agent_tools, ToolBackend};

    fn by_name(tools: &[Arc<dyn ToolBackend>], name: &str) -> Arc<dyn ToolBackend> {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
            .clone()
    }

    fn text_schema(tool: &dyn ToolBackend) -> Value {
        tool.schema_json().expect("agent tools expose schemas")
    }

    #[tokio::test]
    async fn context_tools_match_shared_specs_and_read_write_blackboard() {
        let context = ContextStore::new();
        let tools = context_agent_tools(context.clone(), "reviewer");
        let shared_specs = ContextStore::agent_tool_specs(false);
        assert_eq!(tools.len(), shared_specs.len());

        for descriptor in shared_specs {
            let tool = by_name(&tools, descriptor["name"].as_str().unwrap());
            assert_eq!(text_schema(tool.as_ref()), descriptor["parameters"]);
            assert_eq!(tool.description(), descriptor["description"]);
            assert_eq!(tool.read_only(), descriptor["read_only"]);
            assert_eq!(tool.mutates(), descriptor["mutates"]);
            assert_eq!(tool.parallel_safe(), descriptor["parallel_safe"]);
        }

        let blackboard = by_name(&tools, "blackboard");
        let write = blackboard
            .call(json!({"action":"write","key":"case","content":"under review"}))
            .await
            .unwrap();
        assert!(write.contains("Successfully"), "{write}");
        let read = blackboard
            .call(json!({"action":"read","key":"case"}))
            .await
            .unwrap();
        assert!(read.contains("under review"), "{read}");

        let write_context = by_name(&tools, "write_context")
            .call(json!({"key":"owner","value":"reviewer"}))
            .await
            .unwrap();
        assert!(write_context.contains("Successfully saved 'owner'"));
        let read_context = by_name(&tools, "read_context")
            .call(json!({"key":"owner"}))
            .await
            .unwrap();
        assert_eq!(read_context, "reviewer");
        assert_eq!(context.get("owner").unwrap().author, "reviewer");
    }

    #[tokio::test]
    async fn memory_tools_match_ffi_descriptors_and_store_then_recall() {
        let memory = MemoryStore::with_default_scope("project");
        let tools = memory_agent_tools(memory.clone());
        let recall = by_name(&tools, "recall_memory");
        let persist = by_name(&tools, "persist_memory");

        assert_eq!(recall.description(), "Search relevant saved memories");
        assert_eq!(
            text_schema(recall.as_ref()),
            json!({"type":"object","properties":{"query":{"type":"string"},"scope":{"type":"string"}},"required":["query"]})
        );
        assert!(recall.read_only());
        assert!(!recall.mutates());
        assert!(recall.parallel_safe());
        assert_eq!(
            text_schema(persist.as_ref()),
            json!({"type":"object","properties":{"key":{"type":"string"},"content":{"type":"string"},"scope":{"type":"string"}},"required":["key","content"]})
        );
        assert!(!persist.read_only());
        assert!(persist.mutates());
        assert!(!persist.parallel_safe());

        assert_eq!(
            persist
                .call(json!({"key":"policy","content":"Keep receipts for seven years."}))
                .await
                .unwrap(),
            r#"{"ok":true}"#
        );
        assert_eq!(
            memory.get("policy", Some("project")).as_deref(),
            Some("Keep receipts for seven years.")
        );
        assert_eq!(
            recall.call(json!({"query":"receipts"})).await.unwrap(),
            "[PROJECT] policy: Keep receipts for seven years."
        );
        assert_eq!(
            recall
                .call(json!({"query":"receipts","scope":"missing"}))
                .await
                .unwrap(),
            ""
        );
    }

    #[tokio::test]
    async fn skill_tools_progressively_search_read_and_activate() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("invoice-review");
        fs::create_dir_all(first.join("references")).unwrap();
        fs::write(
            first.join("SKILL.md"),
            "---\nname: invoice-review\ndescription: Review invoice records\n---\nCheck invoice totals against purchase orders.",
        )
        .unwrap();
        fs::write(
            first.join("references/policy.md"),
            "Retain each invoice for seven years.",
        )
        .unwrap();
        let second = directory.path().join("risk-review");
        fs::create_dir_all(&second).unwrap();
        fs::write(
            second.join("SKILL.md"),
            "---\nname: risk-review\ndescription: Assess operational risk\n---\nIdentify current operational risks.",
        )
        .unwrap();

        let catalog = SkillCatalog::new();
        let (loaded, diagnostics) = catalog.add_search_path(directory.path().to_str().unwrap());
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(loaded, ["invoice-review", "risk-review"]);
        let tools = skill_agent_tools(catalog.clone(), Some(1));
        let search = by_name(&tools, "search_skills");
        let read = by_name(&tools, "read_skill");
        let activate = by_name(&tools, "activate_skill");

        assert_eq!(search.description(), "Search skills by keyword");
        assert_eq!(
            text_schema(search.as_ref()),
            json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1}},"required":["query"]})
        );
        assert!(search.read_only() && search.parallel_safe());
        assert_eq!(
            text_schema(read.as_ref()),
            json!({"type":"object","properties":{"name":{"type":"string"},"file_path":{"type":"string","description":"Optional relative path to a listed reference file"}},"required":["name"],"additionalProperties":false})
        );
        assert!(read.read_only() && read.parallel_safe());
        assert_eq!(
            text_schema(activate.as_ref()),
            json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]})
        );
        assert!(!activate.read_only() && activate.mutates() && !activate.parallel_safe());

        assert_eq!(
            search
                .call(json!({"query":"invoice","limit":5}))
                .await
                .unwrap(),
            r#"{"skills":["invoice-review"]}"#
        );
        assert_eq!(
            read.call(json!({"name":"invoice-review","file_path":"references/policy.md"}))
                .await
                .unwrap(),
            r#"{"content":"Retain each invoice for seven years."}"#
        );
        assert_eq!(
            read.call(json!({"name":"invoice-review"})).await.unwrap(),
            r#"{"content":"Check invoice totals against purchase orders.","references":["references/policy.md"]}"#
        );
        assert_eq!(
            activate
                .call(json!({"name":"invoice-review"}))
                .await
                .unwrap(),
            "Check invoice totals against purchase orders."
        );
        assert_eq!(catalog.active_skills(), ["invoice-review"]);
        assert_eq!(
            activate.call(json!({"name":"risk-review"})).await.unwrap(),
            "Identify current operational risks."
        );
        assert_eq!(catalog.active_skills(), ["risk-review"]);
    }

    #[tokio::test]
    async fn invalid_skill_search_limits_fail_before_search() {
        let tools = skill_agent_tools(SkillCatalog::new(), None);
        let search = by_name(&tools, "search_skills");
        let error = search
            .call(json!({"query":"x","limit":0}))
            .await
            .unwrap_err();
        assert_eq!(error, "limit must be a positive integer");
    }

    #[test]
    fn tool_schema_for_blackboard_is_shared_context_schema() {
        let tools = context_agent_tools(ContextStore::new(), "agent");
        let blackboard = by_name(&tools, "blackboard");
        assert_eq!(
            text_schema(blackboard.as_ref()),
            ContextStore::blackboard_tool_schema()
        );
    }
}

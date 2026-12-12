use crate::os_sandbox::LocalSandbox;
use crate::safe_expression;
use async_trait::async_trait;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Return the canonical sandbox tool descriptors used by the Rust and host SDKs.
/// When requested, include the deterministic expression evaluator in addition
/// to the filesystem and process tools.
pub fn tool_catalog(include_eval: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({"name":"read_file","operation":"sandbox.read_file","description":"Read lines from a file with line numbers (1-indexed).","parameters":{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1,"default":1},"limit":{"type":"integer","minimum":1,"default":2000}},"required":["path"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
        json!({"name":"write_file","operation":"sandbox.write_file","description":"Write content to a file, creating parent directories if needed.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]},"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
        json!({"name":"edit_file","operation":"sandbox.edit_file","description":"Replace an exact unique target string with replacement content in a file.","parameters":{"type":"object","properties":{"path":{"type":"string"},"target":{"type":"string"},"replacement":{"type":"string"}},"required":["path","target","replacement"]},"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
        json!({"name":"delete","operation":"sandbox.delete","description":"Delete a file or directory recursively within the workspace.","parameters":{"type":"object","properties":{"path":{"type":"string"},"recursive":{"type":"boolean","default":true}},"required":["path"]},"base_payload":{"recursive":true},"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
        json!({"name":"ls","operation":"sandbox.ls","description":"List files and directories in a path.","parameters":{"type":"object","properties":{"path":{"type":"string","default":"."}}},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
        json!({"name":"glob","operation":"sandbox.glob","description":"Find files matching a glob pattern.","parameters":{"type":"object","properties":{"pattern":{"type":"string","default":"*"},"path":{"type":"string","default":"."}}},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
        json!({"name":"grep","operation":"sandbox.grep","description":"Search for a text or regex pattern across files.","parameters":{"type":"object","properties":{"query":{"type":"string"},"path":{"type":"string","default":"."},"case_sensitive":{"type":"boolean","default":true}},"required":["query"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
        json!({"name":"execute","operation":"sandbox.execute","description":"Execute a shell command in the workspace directory.","parameters":{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"number","minimum":0.001,"default":30}},"required":["command"]},"result_text_field":"output","read_only":false,"mutates":true,"parallel_safe":false}),
        json!({"name":"eval_code","operation":"sandbox.eval_expression","description":"Evaluate restricted deterministic math, JSON, and collection expressions; this is not an OS sandbox.","parameters":{"type":"object","properties":{"code":{"type":"string"}},"required":["code"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}),
    ];
    if !include_eval {
        tools.retain(|tool| tool["name"] != "eval_code");
    }
    tools
}

/// Build direct Rust `ToolBackend`s backed by a local workspace sandbox.
/// The standard set excludes `eval_code` to match the other SDK sandbox helpers.
pub fn agent_tools(sandbox: &LocalSandbox) -> Vec<Arc<dyn ToolBackend>> {
    agent_tools_with_eval(sandbox, false)
}

/// Build local sandbox tools, optionally including the restricted expression evaluator.
pub fn agent_tools_with_eval(
    sandbox: &LocalSandbox,
    include_eval: bool,
) -> Vec<Arc<dyn ToolBackend>> {
    let sandbox = Arc::new(sandbox.clone());
    let descriptors = tool_catalog(include_eval);
    descriptors
        .into_iter()
        .map(|descriptor| {
            Arc::new(SandboxTool {
                sandbox: sandbox.clone(),
                descriptor,
            }) as Arc<dyn ToolBackend>
        })
        .collect()
}

impl LocalSandbox {
    /// Return the canonical Rust-owned sandbox tool descriptors. When
    /// `include_eval` is true, the restricted `eval_code` descriptor is added.
    pub fn agent_tool_catalog(include_eval: bool) -> Vec<Value> {
        tool_catalog(include_eval)
    }

    /// Attach the standard sandbox tools to a Rust `Agent` builder with
    /// `.tools(sandbox.agent_tools())`.
    pub fn agent_tools(&self) -> Vec<Arc<dyn ToolBackend>> {
        agent_tools(self)
    }

    /// Attach filesystem/process tools plus the restricted `eval_code` tool.
    pub fn agent_tools_with_eval(&self) -> Vec<Arc<dyn ToolBackend>> {
        agent_tools_with_eval(self, true)
    }
}

struct SandboxTool {
    sandbox: Arc<LocalSandbox>,
    descriptor: Value,
}

impl SandboxTool {
    fn execute(&self, arguments: Value) -> Result<String, String> {
        let string = |key: &str, default: &str| -> String {
            arguments
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_string()
        };
        let boolean = |key: &str, default: bool| {
            arguments
                .get(key)
                .and_then(Value::as_bool)
                .unwrap_or(default)
        };
        let integer = |key: &str, default: usize| {
            arguments
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(default)
        };
        let output = match self.descriptor["name"].as_str().unwrap_or_default() {
            "read_file" => self.sandbox.read_file(
                &string("path", ""),
                integer("offset", 1),
                integer("limit", 2000),
            ),
            "write_file" => self
                .sandbox
                .write_file(&string("path", ""), &string("content", "")),
            "edit_file" => self.sandbox.edit_file(
                &string("path", ""),
                &string("target", ""),
                &string("replacement", ""),
            ),
            "delete" => self
                .sandbox
                .delete(&string("path", ""), boolean("recursive", true)),
            "ls" => self.sandbox.ls(&string("path", ".")),
            "glob" => self
                .sandbox
                .glob(&string("pattern", "*"), &string("path", ".")),
            "grep" => self.sandbox.grep(
                &string("query", ""),
                &string("path", "."),
                boolean("case_sensitive", true),
            ),
            "execute" => {
                let command = string("command", "");
                let defaults = self.sandbox.command_defaults;
                let timeout_seconds = arguments
                    .get("timeout")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| defaults.timeout_seconds());
                if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
                    return Err("timeout must be a positive finite number".into());
                }
                let result = self.sandbox.execute_process(
                    &command,
                    Duration::try_from_secs_f64(timeout_seconds)
                        .map_err(|error| format!("Invalid timeout: {error}"))?,
                    defaults.limits(),
                )?;
                Ok(format_process_output(result, timeout_seconds))
            }
            "eval_code" => Ok(safe_expression::evaluate(&string("code", ""))),
            name => Err(format!("Unknown sandbox tool '{name}'")),
        }?;
        Ok(output)
    }
}

#[async_trait]
impl ToolBackend for SandboxTool {
    fn name(&self) -> &str {
        self.descriptor["name"].as_str().unwrap_or_default()
    }

    fn description(&self) -> &str {
        self.descriptor["description"].as_str().unwrap_or_default()
    }

    fn schema_json(&self) -> Option<Value> {
        self.descriptor.get("parameters").cloned()
    }

    fn read_only(&self) -> bool {
        self.descriptor["read_only"].as_bool().unwrap_or(false)
    }

    fn mutates(&self) -> bool {
        self.descriptor["mutates"].as_bool().unwrap_or(true)
    }

    fn parallel_safe(&self) -> bool {
        self.descriptor["parallel_safe"].as_bool().unwrap_or(false)
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        let sandbox = self.sandbox.clone();
        let descriptor = self.descriptor.clone();
        tokio::task::spawn_blocking(move || {
            SandboxTool {
                sandbox,
                descriptor,
            }
            .execute(arguments)
        })
        .await
        .map_err(|error| format!("Sandbox tool worker failed: {error}"))?
    }
}

fn format_process_output(
    result: crate::os_sandbox::ProcessExecution,
    timeout_seconds: f64,
) -> String {
    if result.timed_out {
        return format!("Error: Command timed out after {timeout_seconds} seconds.");
    }
    let mut parts = Vec::new();
    if !result.stdout.is_empty() {
        parts.push(result.stdout);
    }
    if !result.stderr.is_empty() {
        parts.push(format!("[stderr]: {}", result.stderr));
    }
    parts.push(format!("[exit_code: {}]", result.exit_code.unwrap_or(-1)));
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{agent_tools, agent_tools_with_eval, tool_catalog};
    use crate::os_sandbox::LocalSandbox;
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn local_sandbox_tools_match_the_shared_catalog_and_execute() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "hello\nworld\n").unwrap();
        let sandbox = LocalSandbox::new(dir.path().to_str().unwrap());

        let tools = agent_tools(&sandbox);
        let read = tools
            .iter()
            .find(|tool| tool.name() == "read_file")
            .unwrap();
        assert_eq!(
            read.schema_json().unwrap(),
            tool_catalog(false)[0]["parameters"]
        );
        assert!(read.read_only());
        assert!(!read.mutates());
        assert_eq!(
            read.call(json!({"path":"hello.txt"})).await.unwrap(),
            "1: hello\n2: world"
        );

        let with_eval = agent_tools_with_eval(&sandbox, true);
        assert!(with_eval.iter().any(|tool| tool.name() == "eval_code"));
        let eval = with_eval
            .iter()
            .find(|tool| tool.name() == "eval_code")
            .unwrap();
        assert_eq!(eval.call(json!({"code":"1 + 2"})).await.unwrap(), "3");
    }
}

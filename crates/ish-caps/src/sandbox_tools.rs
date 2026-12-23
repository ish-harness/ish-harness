use crate::coding_tools::{coding_tool_catalog, ToolSelection};
use crate::os_sandbox::LocalSandbox;
use ish_data_plane::tool_backend::ToolBackend;
use serde_json::Value;
use std::sync::Arc;

/// The tool set a Rust `Agent` builder mounts for a sandbox: the built-in tools of 0.2.1 (`bash`,
/// `read`, `edit`, `write`) with `grep`, `glob`, `ls` and `delete`, plus `eval_code` when asked.
pub(crate) fn selection(include_eval: bool) -> ToolSelection {
    ToolSelection {
        read_only_mode: false,
        ls: true,
        eval_code: include_eval,
        delete: true,
        grep: true,
        glob: true,
    }
}

impl LocalSandbox {
    /// The descriptors of the tools [`agent_tools`](Self::agent_tools) mounts (the built-in tool
    /// catalog); with `include_eval`, `eval_code` too.
    pub fn agent_tool_catalog(include_eval: bool) -> Vec<Value> {
        coding_tool_catalog(&selection(include_eval))
    }

    /// The built-in tools bound to this sandbox, for a Rust `Agent` builder:
    /// `.tools(sandbox.agent_tools())`.
    pub fn agent_tools(&self) -> Vec<Arc<dyn ToolBackend>> {
        self.coding_tools(&selection(false)).tools
    }

    /// [`agent_tools`](Self::agent_tools) plus the restricted `eval_code` tool.
    pub fn agent_tools_with_eval(&self) -> Vec<Arc<dyn ToolBackend>> {
        self.coding_tools(&selection(true)).tools
    }
}

#[cfg(test)]
mod tests {
    use crate::os_sandbox::LocalSandbox;
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn local_sandbox_tools_are_the_built_in_tools_and_execute() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "hello\nworld\n").unwrap();
        let sandbox = LocalSandbox::new(dir.path().to_str().unwrap());

        let tools = sandbox.agent_tools();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(
            names,
            ["bash", "read", "edit", "write", "grep", "glob", "ls", "delete"]
        );
        let catalog = LocalSandbox::agent_tool_catalog(false);
        let read = tools.iter().find(|tool| tool.name() == "read").unwrap();
        assert_eq!(read.schema_json().unwrap(), catalog[1]["parameters"]);
        assert!(read.read_only());
        assert!(read
            .call(json!({"path":"hello.txt"}))
            .await
            .unwrap()
            .contains("hello"));

        let with_eval = sandbox.agent_tools_with_eval();
        let eval = with_eval
            .iter()
            .find(|tool| tool.name() == "eval_code")
            .unwrap();
        assert_eq!(eval.call(json!({"code":"1 + 2"})).await.unwrap(), "3");
    }
}

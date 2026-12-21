//! Session-scoped MCP servers: started by the session from the definitions it was given (ACP
//! `session/new` / `session/load`, `AgentSessionOptions.mcp_servers`, HTTP `load`), mounted as tools
//! of that session only and stopped when it closes.

use async_trait::async_trait;
use ish_caps::mcp::transports::NativeMcpClient;
use ish_data_plane::events::McpServerSpec;
use ish_data_plane::tool_backend::{ToolBackend, ToolCallError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// One running MCP server and the tools it listed.
pub struct McpConnection {
    pub spec: McpServerSpec,
    pub client: Arc<NativeMcpClient>,
    pub tools: Vec<Arc<McpTool>>,
}

/// An MCP tool as an ish tool: `mcp__<server>__<tool>`.
pub struct McpTool {
    full_name: String,
    remote_name: String,
    description: String,
    schema: Value,
    read_only: bool,
    client: Arc<NativeMcpClient>,
}

impl McpTool {
    pub fn read_only_hint(&self) -> bool {
        self.read_only
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[async_trait]
impl ToolBackend for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.client.call_tool(&self.remote_name, &arguments).await
    }
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.client
            .call_tool(&self.remote_name, &arguments)
            .await
            .map_err(ToolCallError::Recoverable)
    }
    fn schema_json(&self) -> Option<Value> {
        Some(self.schema.clone())
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
}

/// Start one server and list its tools.
pub async fn start_server(
    spec: &McpServerSpec,
    cwd: Option<&str>,
) -> Result<McpConnection, String> {
    const TIMEOUT_SECS: f64 = 30.0;
    let client = match spec.transport.as_str() {
        "stdio" => {
            let mut command = vec![spec.command.clone().unwrap_or_default()];
            command.extend(spec.args.iter().cloned());
            let env: HashMap<String, String> = spec
                .env
                .iter()
                .map(|p| (p.name.clone(), p.value.clone()))
                .collect();
            NativeMcpClient::start_stdio(
                command,
                cwd.map(str::to_string),
                if env.is_empty() { None } else { Some(env) },
                TIMEOUT_SECS,
            )
            .await?
        }
        "http" | "sse" => {
            let headers: HashMap<String, String> = spec
                .headers
                .iter()
                .map(|p| (p.name.clone(), p.value.clone()))
                .collect();
            NativeMcpClient::start_http(
                spec.url.clone().unwrap_or_default(),
                if headers.is_empty() {
                    None
                } else {
                    Some(headers)
                },
                TIMEOUT_SECS,
            )
            .await?
        }
        other => return Err(format!("unknown MCP transport '{other}'")),
    };
    let client = Arc::new(client);
    let listed = match client.list_tools().await {
        Ok(listed) => listed,
        Err(error) => {
            client.close().await;
            return Err(error);
        }
    };
    let server = sanitize(&spec.name);
    let tools = listed
        .iter()
        .filter_map(|tool| {
            let remote = tool.get("name")?.as_str()?.to_string();
            Some(Arc::new(McpTool {
                full_name: format!("mcp__{server}__{}", sanitize(&remote)),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                schema: tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                read_only: tool
                    .pointer("/annotations/readOnlyHint")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                remote_name: remote,
                client: client.clone(),
            }))
        })
        .collect();
    Ok(McpConnection {
        spec: spec.clone(),
        client,
        tools,
    })
}

pub async fn stop_all(connections: Vec<McpConnection>) {
    for connection in connections {
        connection.client.close().await;
    }
}

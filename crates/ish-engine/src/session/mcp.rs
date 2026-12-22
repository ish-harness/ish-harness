//! Session-scoped MCP servers: started by the session from the definitions it was given (ACP
//! `session/new` / `session/load`, `AgentSessionOptions.mcp_servers`, HTTP `load`), mounted as tools
//! of that session only and stopped when it closes.

use async_trait::async_trait;
use ish_caps::mcp::tool_parts_text;
use ish_caps::mcp::transports::NativeMcpClient;
use ish_data_plane::events::McpServerSpec;
use ish_data_plane::tool_backend::{ToolBackend, ToolCallContext, ToolCallError, ToolOutput};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The longest tool name providers accept.
pub const MAX_TOOL_NAME: usize = 64;

/// One running MCP server and the tools it listed.
pub struct McpConnection {
    pub spec: McpServerSpec,
    pub client: Arc<NativeMcpClient>,
    pub tools: Vec<Arc<McpTool>>,
}

/// An MCP tool as an ish tool: `mcp__<server>__<tool>` (made unique and at most
/// [`MAX_TOOL_NAME`] characters by [`session_tools`]).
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

    async fn call_parts_inner(&self, arguments: Value) -> Result<ToolOutput, ToolCallError> {
        let output = self
            .client
            .call_tool_output(&self.remote_name, &arguments)
            .await
            .map_err(ToolCallError::Recoverable)?;
        if output.is_error {
            return Err(ToolCallError::Recoverable(output.text()));
        }
        Ok(ToolOutput::from_parts(output.parts))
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
        self.call_parts_inner(arguments)
            .await
            .map(|output| tool_parts_text(&output.parts))
            .map_err(|error| match error {
                ToolCallError::Recoverable(message)
                | ToolCallError::RecoverableObservation(message)
                | ToolCallError::Fatal(message) => message,
            })
    }
    async fn call_classified(&self, arguments: Value) -> Result<String, ToolCallError> {
        self.call_parts_inner(arguments)
            .await
            .map(|output| tool_parts_text(&output.parts))
    }
    /// The tool's content as parts (images included); a result the server flagged `isError` is
    /// a failed call the model sees as a tool error.
    async fn call_parts(
        &self,
        arguments: Value,
        _context: ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        self.call_parts_inner(arguments).await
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
        "sse" => {
            return Err(format!(
                "MCP server '{}': {}",
                spec.name,
                ish_data_plane::events::MCP_SSE_TRANSPORT_UNSUPPORTED
            ))
        }
        "http" => {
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

/// FNV-1a, 64-bit: a hash that is the same in every process and release.
fn stable_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The name an MCP tool is offered to a model under, the one rule for every MCP tool ish offers
/// (session MCP servers and an agent definition's MCP clients). `preferred` is sanitized (every
/// character outside `A-Z a-z 0-9 _ -` becomes `_`); it is kept when that is at most
/// [`MAX_TOOL_NAME`] characters and not in `used`. Otherwise it is its first 47 characters, `_`
/// and 16 hex digits of a hash of `identity` (a string that tells this tool from every other,
/// stable across runs), then `_2`, `_3`, ... (shortening the front) while that is taken. The
/// caller adds the result to `used`, so offering tools in a fixed order gives the same names
/// every time; a call still reaches the tool by its own name.
pub fn offered_tool_name(preferred: &str, identity: &str, used: &HashSet<String>) -> String {
    let base = sanitize(preferred);
    if !base.is_empty() && base.len() <= MAX_TOOL_NAME && !used.contains(&base) {
        return base;
    }
    // sanitized names are ASCII, so byte slicing is safe
    let hash = format!("{:016x}", stable_hash(identity));
    let hashed = format!(
        "{}_{hash}",
        &base[..base.len().min(MAX_TOOL_NAME - hash.len() - 1)]
    );
    if !used.contains(&hashed) {
        return hashed;
    }
    (2u32..)
        .map(|n| {
            let suffix = format!("_{hash}_{n}");
            format!(
                "{}{suffix}",
                &base[..base.len().min(MAX_TOOL_NAME - suffix.len())]
            )
        })
        .find(|name| !used.contains(name))
        .expect("an unused name")
}

/// The tools of a session's MCP servers as a turn offers them: `mcp__<server>__<tool>` (both
/// parts sanitized) named by [`offered_tool_name`] against `taken` (the turn's other tools) and
/// the MCP tools before it, identified by the server's and the tool's own names. Servers and
/// tools keep their listed order, so the names are the same every turn.
pub fn session_tools(
    connections: &[McpConnection],
    taken: &HashSet<String>,
) -> Vec<Arc<dyn ToolBackend>> {
    let mut used: HashSet<String> = taken.clone();
    let mut out: Vec<Arc<dyn ToolBackend>> = Vec::new();
    for connection in connections {
        for tool in &connection.tools {
            let identity = format!("{}\u{0}{}", connection.spec.name, tool.remote_name);
            let name = offered_tool_name(&tool.full_name, &identity, &used);
            used.insert(name.clone());
            if name == tool.full_name {
                out.push(tool.clone());
            } else {
                out.push(Arc::new(McpTool {
                    full_name: name,
                    remote_name: tool.remote_name.clone(),
                    description: tool.description.clone(),
                    schema: tool.schema.clone(),
                    read_only: tool.read_only,
                    client: tool.client.clone(),
                }));
            }
        }
    }
    out
}

pub async fn stop_all(connections: Vec<McpConnection>) {
    for connection in connections {
        connection.client.close().await;
    }
}

#[cfg(test)]
mod tests {
    //! Session MCP tools against a scripted stdio server, and the refusal of the legacy `sse`
    //! transport at every place a server spec is accepted. The server cases need Python 3
    //! (`python3`, `python` or `py -3`) and print a line starting `SKIP session mcp:` without it.

    use super::*;
    use crate::session::{
        FnSessionFactory, ProcessJobs, SessionHost, SessionHostConfig, SessionStore,
    };
    use ish_data_plane::events::{SessionOptions, UiError};
    use ish_data_plane::types::MessagePart;

    const SERVER: &str = r#"
import json, sys
mode = sys.argv[1]
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message or "method" not in message:
        continue
    method, request_id = message["method"], message["id"]
    if method == "initialize":
        result = {"protocolVersion": message["params"]["protocolVersion"],
                  "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "probe", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call" and mode == "is_error":
        result = {"content": [{"type": "text", "text": "the probe broke"}], "isError": True}
    elif method == "tools/call":
        result = {"content": [
            {"type": "text", "text": "a picture"},
            {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
            {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
        ]}
    else:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request_id,
                                     "error": {"code": -32601, "message": "Method not found"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}) + "\n")
    sys.stdout.flush()
"#;

    fn python() -> Option<Vec<String>> {
        [&["python3"][..], &["python"], &["py", "-3"]]
            .into_iter()
            .find(|words| {
                std::process::Command::new(words[0])
                    .args(&words[1..])
                    .args(["-c", "import sys; print(sys.version_info[0])"])
                    .output()
                    .map(|out| {
                        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "3"
                    })
                    .unwrap_or(false)
            })
            .map(|words| words.iter().map(|w| w.to_string()).collect())
    }

    /// The one tool of a scripted server in `mode`, with the server's connection.
    async fn probe(mode: &str) -> Option<(tempfile::TempDir, McpConnection)> {
        let Some(python) = python() else {
            println!("SKIP session mcp: no Python 3 interpreter (tried python3, python, py -3)");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut args: Vec<String> = python[1..].to_vec();
        args.push(script.to_string_lossy().into_owned());
        args.push(mode.to_string());
        let spec = McpServerSpec {
            name: "fake".into(),
            transport: "stdio".into(),
            command: Some(python[0].clone()),
            args,
            env: Vec::new(),
            url: None,
            headers: Vec::new(),
        };
        let connection = start_server(&spec, None).await.unwrap();
        Some((dir, connection))
    }

    fn context() -> ToolCallContext<'static> {
        ToolCallContext {
            source_data: None,
            cancellation: None,
            trace_id: None,
            parent_span_id: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tool_error_result_is_a_failed_tool_call() {
        let Some((_dir, connection)) = probe("is_error").await else {
            return;
        };
        let tool = connection.tools[0].clone();
        let outcome = tool.call_parts(json!({}), context()).await;
        assert_eq!(
            outcome,
            Err(ToolCallError::Recoverable("the probe broke".into()))
        );
        assert_eq!(
            tool.call_classified(json!({})).await,
            Err(ToolCallError::Recoverable("the probe broke".into()))
        );
        stop_all(vec![connection]).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_image_result_reaches_the_model_as_an_image_part() {
        let Some((_dir, connection)) = probe("image").await else {
            return;
        };
        let tool = connection.tools[0].clone();
        let output = tool.call_parts(json!({}), context()).await.unwrap();
        assert_eq!(output.parts.len(), 3, "{:?}", output.parts);
        assert_eq!(output.parts[0], MessagePart::text("a picture"));
        assert_eq!(
            output.parts[1],
            MessagePart::image("image/png", "iVBORw0KGgo=")
        );
        assert!(
            matches!(&output.parts[2], MessagePart::Text { text } if text.contains("audio")),
            "{:?}",
            output.parts
        );
        stop_all(vec![connection]).await;
    }

    /// The session path's naming rule, which the agent path follows too: a tool of the turn keeps
    /// its name, and an MCP tool whose name it takes is offered under the derived name.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_mcp_tool_named_like_another_tool_of_the_turn_is_renamed() {
        let Some((_dir, connection)) = probe("is_error").await else {
            return;
        };
        let own = connection.tools[0].name().to_string();
        let alone = session_tools(std::slice::from_ref(&connection), &HashSet::new());
        assert_eq!(alone[0].name(), own);
        let taken = HashSet::from([own.clone()]);
        let offered = session_tools(std::slice::from_ref(&connection), &taken);
        assert_eq!(offered.len(), 1);
        assert!(
            offered[0].name().starts_with(&format!("{own}_"))
                && offered[0].name().len() == own.len() + 17,
            "{}",
            offered[0].name()
        );
        stop_all(vec![connection]).await;
    }

    fn sse_spec() -> McpServerSpec {
        McpServerSpec {
            name: "legacy".into(),
            transport: "sse".into(),
            command: None,
            args: Vec::new(),
            env: Vec::new(),
            url: Some("http://127.0.0.1:9/sse".into()),
            headers: Vec::new(),
        }
    }

    fn assert_sse_refused(error: &str) {
        assert!(
            error.contains("MCP server 'legacy'")
                && error.contains(ish_data_plane::events::MCP_SSE_TRANSPORT_UNSUPPORTED),
            "{error}"
        );
    }

    fn host() -> SessionHost {
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open_in_memory().unwrap()),
            factory: Arc::new(FnSessionFactory::new(|_| {
                Err(UiError::invalid_request("no turns in this test"))
            })),
            jobs: ProcessJobs::new(),
        })
    }

    #[tokio::test]
    async fn the_legacy_sse_transport_is_refused_wherever_a_spec_is_accepted() {
        // The spec itself, as every entry point checks it.
        assert_sse_refused(&sse_spec().validate().unwrap_err().message);
        // ACP session/new and session/load.
        let acp = ish_data_plane::acp::mapping::mcp_servers_from_acp(&json!([
            {"type": "sse", "name": "legacy", "url": "http://127.0.0.1:9/sse", "headers": []}
        ]));
        assert_sse_refused(&acp.unwrap_err().message);
        // A session started or loaded with it (the SDKs' AgentSession, POST /api/sessions and
        // the HTTP load go through these).
        let host = host();
        let started = host
            .start_session(SessionOptions {
                mcp_servers: vec![sse_spec()],
                ..SessionOptions::default()
            })
            .await;
        assert_sse_refused(&started.err().expect("refused").message);
        let loaded = host.load_session("any", Some(vec![sse_spec()])).await;
        assert_sse_refused(&loaded.err().expect("refused").message);
        // Starting the server directly.
        assert_sse_refused(
            &start_server(&sse_spec(), None)
                .await
                .err()
                .expect("refused"),
        );
    }
}

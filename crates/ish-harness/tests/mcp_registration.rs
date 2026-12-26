use ish_harness::{McpServer, McpServerOptions, Tool};
use serde_json::json;

#[test]
fn repeated_mcp_tools_keep_the_first_handler() {
    let server = McpServer::new(McpServerOptions::new()).unwrap();
    let tool = |answer: &'static str| Tool::new("echo", "Echo", "", move |_, _| Ok(json!(answer)));
    let request = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"echo","arguments":{}}});
    let first = server
        .handle(request.clone(), vec![tool("first"), tool("second")])
        .unwrap()
        .unwrap();
    let again = server
        .handle(request, vec![tool("later")])
        .unwrap()
        .unwrap();
    assert_eq!(first["result"]["content"][0]["text"], "first");
    assert_eq!(again["result"]["content"][0]["text"], "first");
    server.close().unwrap();
}

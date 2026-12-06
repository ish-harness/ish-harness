use super::{handles::UniversalHandleRegistry, next_handle};
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "mcp.client.request"
            | "mcp.client.notification"
            | "mcp.client.result"
            | "mcp.client.route_response"
            | "mcp.client.tools"
            | "mcp.client.catalog"
            | "mcp.client.catalog_page"
            | "mcp.client.catalog_continue"
            | "mcp.client.tool_text"
            | "mcp.server.dispatch"
            | "mcp.server.complete_tool"
            | "mcp.server.complete_result"
            | "mcp.server.error"
            | "mcp.transport.start_stdio"
            | "mcp.transport.start_http"
            | "mcp.transport.call"
            | "mcp.transport.notify"
            | "mcp.transport.close"
    ) {
        return None;
    }

    Some((|| match op {
        "mcp.client.request" => {
            let id = args.get("id").cloned().unwrap_or(Value::Null);
            let method = args.get("method").and_then(Value::as_str).unwrap_or("");
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            let protocol_version = args
                .get("protocol_version")
                .and_then(Value::as_str)
                .unwrap_or(crate::mcp::MCP_MODERN_VERSION);
            let client_name = args
                .get("client_name")
                .and_then(Value::as_str)
                .unwrap_or("ish");
            let client_version = args
                .get("client_version")
                .and_then(Value::as_str)
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            Ok(crate::mcp::client_request(
                id,
                method,
                params,
                protocol_version,
                client_name,
                client_version,
            ))
        }
        "mcp.client.notification" => {
            let method = args.get("method").and_then(Value::as_str).unwrap_or("");
            Ok(crate::mcp::client_notification(
                method,
                args.get("params").cloned().unwrap_or_else(|| json!({})),
            ))
        }
        "mcp.client.result" => {
            let response = args
                .get("response")
                .ok_or("mcp.client.result requires response")?;
            Ok(crate::mcp::client_result_for_id(
                response,
                args.get("expected_id"),
            )?)
        }
        "mcp.client.route_response" => {
            let response_json = args
                .get("response_json")
                .and_then(Value::as_str)
                .ok_or("mcp.client.route_response requires response_json")?;
            let (id, result) = crate::mcp::client_route_response(response_json)?;
            match result {
                Ok(result) => Ok(json!({"id": id, "result": result})),
                Err(error) => Ok(json!({"id": id, "error": error})),
            }
        }
        "mcp.client.tools" => {
            let result = args
                .get("result")
                .ok_or("mcp.client.tools requires result")?;
            Ok(json!({"tools": crate::mcp::client_tools(result)?}))
        }
        "mcp.client.catalog" => {
            let result = args
                .get("result")
                .ok_or("mcp.client.catalog requires result")?;
            let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"items": crate::mcp::client_catalog(result, kind)?}))
        }
        "mcp.client.catalog_page" => {
            let result = args
                .get("result")
                .ok_or("mcp.client.catalog_page requires result")?;
            let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
            let (items, next_cursor) = crate::mcp::client_catalog_page(result, kind)?;
            Ok(json!({"items": items, "next_cursor": next_cursor}))
        }
        "mcp.client.catalog_continue" => {
            let next_cursor = match args.get("next_cursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(cursor)) => Some(cursor.as_str()),
                Some(_) => return Err("next_cursor must be a string or null".into()),
            };
            let seen_cursors = args
                .get("seen_cursors")
                .and_then(Value::as_array)
                .ok_or("mcp.client.catalog_continue requires seen_cursors")?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or("seen_cursors entries must be strings")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let pages_returned = args
                .get("pages_returned")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or("mcp.client.catalog_continue requires unsigned pages_returned")?;
            let should_continue =
                crate::mcp::client_catalog_continue(next_cursor, &seen_cursors, pages_returned)?;
            Ok(json!({"continue": should_continue}))
        }
        "mcp.client.tool_text" => {
            let result = args
                .get("result")
                .ok_or("mcp.client.tool_text requires result")?;
            Ok(json!({"text": crate::mcp::client_tool_text(result)}))
        }
        "mcp.server.dispatch" => {
            let request = args
                .get("request")
                .ok_or("mcp.server.dispatch requires request")?;
            let tools = args
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let resources = args
                .get("resources")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let resource_templates = args
                .get("resource_templates")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let prompts = args
                .get("prompts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let name = args
                .get("server_name")
                .and_then(Value::as_str)
                .unwrap_or("ish-mcp-server");
            let version = args
                .get("server_version")
                .and_then(Value::as_str)
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            Ok(if let Some(raw) = request.as_str() {
                crate::mcp::server_dispatch_json_with_templates(
                    raw,
                    name,
                    version,
                    &tools,
                    &resources,
                    &resource_templates,
                    &prompts,
                    args.get("instructions").and_then(Value::as_str),
                )
            } else {
                crate::mcp::server_dispatch_with_templates(
                    request,
                    name,
                    version,
                    &tools,
                    &resources,
                    &resource_templates,
                    &prompts,
                    args.get("instructions").and_then(Value::as_str),
                )
            })
        }
        "mcp.server.complete_tool" => {
            let id = args
                .get("id")
                .cloned()
                .ok_or("mcp.server.complete_tool requires id")?;
            let modern = args.get("modern").and_then(Value::as_bool).unwrap_or(false);
            let server_name = args
                .get("server_name")
                .and_then(Value::as_str)
                .unwrap_or("ish-mcp-server");
            let server_version = args
                .get("server_version")
                .and_then(Value::as_str)
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            if let Some(tool_result) = args.get("tool_result") {
                let Some(mut tool_result) = tool_result.as_object().cloned() else {
                    return Err("mcp.server.complete_tool tool_result must be an object".into());
                };
                if args.get("is_error").and_then(Value::as_bool) == Some(true) {
                    tool_result.insert("isError".into(), Value::Bool(true));
                }
                Ok(crate::mcp::complete_tool_call_with_schema(
                    id,
                    Value::Object(tool_result),
                    args.get("output_schema"),
                    modern,
                    server_name,
                    server_version,
                ))
            } else if let Some(tool_error) = args.get("tool_error") {
                let kind = tool_error
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or("mcp.server.complete_tool tool_error requires kind")?;
                let message = tool_error
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or("mcp.server.complete_tool tool_error requires message")?;
                let text = match kind {
                    "execution" => format!("Error executing tool: {message}"),
                    "unknown_tool" => {
                        format!("Error executing tool: Unknown MCP tool '{message}'.")
                    }
                    _ => return Err("mcp.server.complete_tool tool_error kind is invalid".into()),
                };
                let tool_result = crate::mcp::prepare_tool_result(
                    Value::String(text),
                    args.get("output_schema").filter(|schema| !schema.is_null()),
                    true,
                )?;
                Ok(crate::mcp::complete_tool_call_with_schema(
                    id,
                    tool_result,
                    args.get("output_schema").filter(|schema| !schema.is_null()),
                    modern,
                    server_name,
                    server_version,
                ))
            } else if let Some(tool_value) = args.get("tool_value") {
                let is_error = args
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let tool_result = crate::mcp::prepare_tool_result(
                    tool_value.clone(),
                    args.get("output_schema").filter(|schema| !schema.is_null()),
                    is_error,
                )?;
                Ok(crate::mcp::complete_tool_call_with_schema(
                    id,
                    tool_result,
                    args.get("output_schema").filter(|schema| !schema.is_null()),
                    modern,
                    server_name,
                    server_version,
                ))
            } else {
                Ok(crate::mcp::complete_tool_call(
                    id,
                    args.get("text").and_then(Value::as_str).unwrap_or(""),
                    args.get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    modern,
                    server_name,
                    server_version,
                ))
            }
        }
        "mcp.server.complete_result" => {
            let id = args
                .get("id")
                .cloned()
                .ok_or("mcp.server.complete_result requires id")?;
            let result = args
                .get("result")
                .cloned()
                .ok_or("mcp.server.complete_result requires result")?;
            if let Some(action) = args.get("action") {
                return crate::mcp::complete_server_callback(
                    action,
                    result,
                    args.get("callback_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    args.get("callback_error_message")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    args.get("server_name")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    args.get("server_version")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
            }
            crate::mcp::complete_server_result(
                id,
                result,
                args.get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("generic"),
                args.get("resource_uri").and_then(Value::as_str),
                args.get("prompt_description").and_then(Value::as_str),
                args.get("modern").and_then(Value::as_bool).unwrap_or(false),
                args.get("cacheable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                args.get("server_name")
                    .and_then(Value::as_str)
                    .unwrap_or("ish-mcp-server"),
                args.get("server_version")
                    .and_then(Value::as_str)
                    .unwrap_or(env!("CARGO_PKG_VERSION")),
            )
        }
        "mcp.server.error" => {
            let id = args
                .get("id")
                .cloned()
                .ok_or("mcp.server.error requires id")?;
            let (default_code, default_message) = match args
                .get("failure_kind")
                .and_then(Value::as_str)
            {
                None => (-32603, "Internal error"),
                Some("completion") => (-32603, "Completion provider failed"),
                Some("resource") => (-32603, "Resource read failed"),
                Some("prompt") => (-32603, "Prompt generation failed"),
                Some(kind) => {
                    return Err(format!(
                        "mcp.server.error failure_kind must be completion, resource, or prompt; got '{kind}'"
                    ));
                }
            };
            let (code, message) = if args.get("failure_kind").is_some() {
                (default_code, default_message)
            } else {
                (
                    args.get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(default_code),
                    args.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(default_message),
                )
            };
            Ok(crate::mcp::server_error(id, code, message))
        }
        "mcp.transport.start_stdio" => {
            let command = args
                .get("command")
                .and_then(Value::as_array)
                .ok_or("mcp.transport.start_stdio requires a command array")?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or("command entries must be strings")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let cwd = args.get("cwd").and_then(Value::as_str).map(str::to_owned);
            let env = match args.get("env") {
                None | Some(Value::Null) => None,
                Some(Value::Object(values)) => Some(
                    values
                        .iter()
                        .map(|(key, value)| {
                            value
                                .as_str()
                                .map(|value| (key.clone(), value.to_owned()))
                                .ok_or_else(|| format!("env value for '{key}' must be a string"))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()?,
                ),
                Some(_) => return Err("env must be an object of string values".into()),
            };
            let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(30.0);
            let client_name = match args.get("client_name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => return Err("client_name must be a string or null".into()),
            };
            let client_version = match args.get("client_version") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(_) => return Err("client_version must be a string or null".into()),
            };
            let client = super::run_on_shared_ffi_runtime_no_enter(async move {
                crate::mcp::transports::NativeMcpClient::start_stdio_with_client_info(
                    command,
                    cwd,
                    env,
                    timeout,
                    client_name,
                    client_version,
                )
                .await
            })??;
            let handle = next_handle("mcp_client");
            reg.mcp_clients
                .insert(handle.clone(), std::sync::Arc::new(client));
            Ok(json!({"handle": handle}))
        }
        "mcp.transport.start_http" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or("url is required")?
                .to_owned();
            let headers = match args.get("headers") {
                None | Some(Value::Null) => None,
                Some(Value::Object(values)) => Some(
                    values
                        .iter()
                        .map(|(key, value)| {
                            value
                                .as_str()
                                .map(|value| (key.clone(), value.to_owned()))
                                .ok_or_else(|| format!("header '{key}' must be a string"))
                        })
                        .collect::<Result<HashMap<_, _>, _>>()?,
                ),
                Some(_) => return Err("headers must be an object of string values".into()),
            };
            let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(30.0);
            let client_name = match args.get("client_name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => return Err("client_name must be a string or null".into()),
            };
            let client_version = match args.get("client_version") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(_) => return Err("client_version must be a string or null".into()),
            };
            let client = super::run_on_shared_ffi_runtime_no_enter(async move {
                crate::mcp::transports::NativeMcpClient::start_http_with_client_info(
                    url,
                    headers,
                    timeout,
                    client_name,
                    client_version,
                )
                .await
            })??;
            let handle = next_handle("mcp_client");
            reg.mcp_clients
                .insert(handle.clone(), std::sync::Arc::new(client));
            Ok(json!({"handle": handle}))
        }
        "mcp.transport.call" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let client = reg
                .mcp_clients
                .get(handle)
                .ok_or("Invalid MCP client handle")?
                .clone();
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            let result = super::run_on_shared_ffi_runtime_no_enter(async move {
                match action.as_str() {
                    "list_tools" => client
                        .list_tools()
                        .await
                        .map(|tools| json!({"tools":tools})),
                    "call_tool" => {
                        let name = params
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or("name is required")?;
                        let arguments = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        client
                            .call_tool(name, &arguments)
                            .await
                            .map(|text| json!({"text":text}))
                    }
                    "list_resources" => client
                        .list_resources()
                        .await
                        .map(|items| json!({"resources":items})),
                    "read_resource" => {
                        let uri = params
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or("uri is required")?;
                        client
                            .read_resource(uri)
                            .await
                            .map(|resource| json!({"resource":resource}))
                    }
                    "list_prompts" => client
                        .list_prompts()
                        .await
                        .map(|items| json!({"prompts":items})),
                    "get_prompt" => {
                        let name = params
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or("name is required")?;
                        let arguments = params.get("arguments");
                        client
                            .get_prompt(name, arguments)
                            .await
                            .map(|prompt| json!({"prompt":prompt}))
                    }
                    "request" => {
                        let method = params
                            .get("method")
                            .and_then(Value::as_str)
                            .ok_or("method is required")?;
                        let request_params =
                            params.get("params").cloned().unwrap_or_else(|| json!({}));
                        client
                            .send_request(method, &request_params)
                            .await
                            .map(|result| json!({"result":result}))
                    }
                    _ => Err(format!("Unknown MCP transport action '{action}'")),
                }
            })?;
            result
        }
        "mcp.transport.notify" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let client = reg
                .mcp_clients
                .get(handle)
                .ok_or("Invalid MCP client handle")?
                .clone();
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .ok_or("method is required")?
                .to_owned();
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            super::run_on_shared_ffi_runtime_no_enter(async move {
                client.send_notification(&method, &params).await
            })??;
            Ok(json!({"sent":true}))
        }
        "mcp.transport.close" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"closed": super::close_registered_handle(reg, handle)?}))
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    #[test]
    fn complete_result_accepts_rust_dispatch_plan_for_success_and_failure() {
        let invoke = |payload: Value| {
            serde_json::from_str::<Value>(&crate::ffi::ish_invoke_json(
                "mcp.server.complete_result",
                &payload.to_string(),
            ))
            .unwrap()
        };
        let action = json!({
            "action":"call_tool", "id":42, "modern":false,
            "output_schema":{"type":"object","properties":{"value":{"type":"integer"}}}
        });
        let success = invoke(json!({"id":42,"result":{"value":7},"action":action}));
        assert_eq!(success["ok"], true, "{success}");
        assert_eq!(success["data"]["result"]["structuredContent"]["value"], 7);

        let failed = invoke(json!({
            "id":42,"result":null,"action":action,"callback_error":true,
            "callback_error_message":"fixture failure"
        }));
        assert_eq!(failed["ok"], true, "{failed}");
        assert_eq!(failed["data"]["result"]["isError"], true);
        assert!(failed["data"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("fixture failure"));
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn abi_dispatches_resource_prompt_and_catalog_operations() {
        let invoke = |operation: &str, payload: Value| {
            let raw = crate::ffi::ish_invoke_json(operation, &payload.to_string());
            serde_json::from_str::<Value>(&raw).unwrap()
        };
        let dispatched = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc":"2.0", "id":4, "method":"resources/read", "params":{"uri":"docs://guide"}},
                "resources": [{"uri":"docs://guide", "name":"guide"}]
            }),
        );
        assert_eq!(dispatched["data"]["action"], "read_resource");

        let malformed = invoke("mcp.server.dispatch", json!({"request":"{"}));
        assert_eq!(malformed["data"]["response"]["error"]["code"], -32700);

        for (kind, expected) in [
            ("completion", "Completion provider failed"),
            ("resource", "Resource read failed"),
            ("prompt", "Prompt generation failed"),
        ] {
            let error = invoke(
                "mcp.server.error",
                json!({"id":4,"failure_kind":kind,"message":"caller text is ignored"}),
            );
            assert_eq!(error["data"]["error"]["code"], -32603);
            assert_eq!(error["data"]["error"]["message"], expected);
            assert_eq!(error["data"]["id"], 4);
        }
        let generic = invoke(
            "mcp.server.error",
            json!({"id":5,"code":-32000,"message":"Custom failure"}),
        );
        assert_eq!(generic["data"]["error"]["code"], -32000);
        assert_eq!(generic["data"]["error"]["message"], "Custom failure");
        let invalid_kind = invoke(
            "mcp.server.error",
            json!({"id":6,"failure_kind":"unsupported"}),
        );
        assert_eq!(invalid_kind["ok"], false);

        let defaults = invoke(
            "mcp.server.dispatch",
            json!({
                "request":{"jsonrpc":"2.0","id":99,"method":"tools/list"},
                "tools":[{"name":"lookup","description":null,"inputSchema":null}]
            }),
        );
        assert_eq!(
            defaults["data"]["response"]["result"]["tools"][0]["description"],
            "Tool lookup"
        );
        assert_eq!(
            defaults["data"]["response"]["result"]["tools"][0]["inputSchema"],
            json!({"type":"object","properties":{}})
        );

        let tool_error = invoke(
            "mcp.server.complete_tool",
            json!({"id":100,"tool_error":{"kind":"execution","message":"lookup failed"}}),
        );
        assert_eq!(
            tool_error["data"]["result"]["content"][0]["text"],
            "Error executing tool: lookup failed"
        );
        assert_eq!(tool_error["data"]["result"]["isError"], true);

        let resource = invoke(
            "mcp.server.complete_result",
            json!({
                "id":1,"kind":"resource","resource_uri":"file://blob",
                "result":{"blob":"aGVsbG8=","mime_type":"application/test"}
            }),
        );
        assert_eq!(
            resource["data"]["result"]["contents"][0],
            json!({"uri":"file://blob","mimeType":"application/test","blob":"aGVsbG8="})
        );

        let completion = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc":"2.0", "id":5, "method":"completion/complete", "params":{
                    "ref":{"type":"ref/prompt", "name":"search"},
                    "argument":{"name":"query", "value":"ru"}
                }},
                "prompts": [{"name":"search", "arguments":[{"name":"query"}]}]
            }),
        );
        assert_eq!(completion["data"]["action"], "complete");

        let templates = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc":"2.0", "id":5, "method":"resources/templates/list", "params":{}},
                "resource_templates": [{"uriTemplate":"file://{path}", "name":"file", "handler":"private"}]
            }),
        );
        assert_eq!(
            templates["data"]["response"]["result"]["resourceTemplates"][0]["uriTemplate"],
            "file://{path}"
        );
        assert!(
            templates["data"]["response"]["result"]["resourceTemplates"][0]
                .get("handler")
                .is_none()
        );

        let read = invoke(
            "mcp.server.dispatch",
            json!({
                "request": {"jsonrpc":"2.0", "id":6, "method":"resources/read", "params":{"uri":"file://guide/intro"}},
                "resource_templates": [{"uriTemplate":"file://{path}", "name":"file"}]
            }),
        );
        assert_eq!(read["data"]["action"], "read_resource");
        assert_eq!(read["data"]["arguments"]["path"], "guide/intro");

        let catalog = invoke(
            "mcp.client.catalog",
            json!({"result":{"prompts":[{"name":"review"}]}, "kind":"prompts"}),
        );
        assert_eq!(catalog["data"]["items"][0]["name"], "review");

        let page = invoke(
            "mcp.client.catalog_page",
            json!({"result":{"tools":[{"name":"first"}], "nextCursor":"opaque"}, "kind":"tools"}),
        );
        assert_eq!(page["data"]["items"][0]["name"], "first");
        assert_eq!(page["data"]["next_cursor"], "opaque");

        let continuation = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor":"opaque", "seen_cursors":[], "pages_returned":1}),
        );
        assert_eq!(continuation["data"]["continue"], true);

        let looped_cursor = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor":"opaque", "seen_cursors":["opaque"], "pages_returned":1}),
        );
        assert_eq!(looped_cursor["ok"], false);

        let malformed_cursor = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor":7, "seen_cursors":[], "pages_returned":1}),
        );
        assert_eq!(malformed_cursor["ok"], false);

        let completed = invoke(
            "mcp.server.complete_result",
            json!({"id":4, "result":{"contents":[]}, "modern":false, "cacheable":false}),
        );
        assert_eq!(completed["data"]["result"]["contents"], json!([]));

        let output_schema = json!({
            "type":"object",
            "properties":{"count":{"type":"integer"}},
            "required":["count"]
        });
        let valid_tool = invoke(
            "mcp.server.complete_tool",
            json!({
                "id":7,
                "tool_result":{"content":[{"type":"text","text":"{\"count\":2}"}],"structuredContent":{"count":2}},
                "output_schema":output_schema,
                "modern":true
            }),
        );
        assert_eq!(
            valid_tool["data"]["result"]["structuredContent"]["count"],
            2
        );
        assert_eq!(valid_tool["data"]["result"]["isError"], false);
        let invalid_tool = invoke(
            "mcp.server.complete_tool",
            json!({
                "id":8,
                "tool_result":{"content":[{"type":"text","text":"{\"count\":\"two\"}"}],"structuredContent":{"count":"two"}},
                "output_schema":output_schema,
                "modern":true
            }),
        );
        assert_eq!(invalid_tool["data"]["result"]["isError"], true);
        assert_eq!(
            invalid_tool["data"]["result"]["content"][0]["text"],
            "Tool output failed validation"
        );

        let shared_value = invoke(
            "mcp.server.complete_tool",
            json!({
                "id":9,
                "tool_value":{"count":2},
                "output_schema":output_schema,
                "modern":true
            }),
        );
        assert_eq!(
            shared_value["data"]["result"]["structuredContent"]["count"],
            2
        );

        let error = invoke(
            "mcp.server.error",
            json!({"id":4, "code":-32603, "message":"failed"}),
        );
        assert_eq!(error["data"]["error"]["message"], "failed");
    }

    #[test]
    fn abi_mcp_http_transport_uses_rust_client_and_handle_lifecycle() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let (header_end, content_length) = loop {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(
                        count > 0,
                        "client closed before request headers/body arrived"
                    );
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(boundary) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&bytes[..boundary]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        if bytes.len() >= boundary + 4 + length {
                            break (boundary, length);
                        }
                    }
                };
                let request: Value =
                    serde_json::from_slice(&bytes[header_end + 4..header_end + 4 + content_length])
                        .unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "server/discover" => {
                        json!({"supportedVersions":[crate::mcp::MCP_MODERN_VERSION]})
                    }
                    "tools/list" => {
                        json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]})
                    }
                    method => panic!("unexpected test MCP method {method}"),
                };
                let response =
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    response.len(),
                    response
                )
                .unwrap();
            }
        });

        let invoke = |operation: &str, payload: Value| {
            let raw = crate::ffi::ish_invoke_json(operation, &payload.to_string());
            serde_json::from_str::<Value>(&raw).unwrap()
        };
        let started = invoke(
            "mcp.transport.start_http",
            json!({"url":format!("http://{address}/mcp"),"timeout":5}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let handle = started["data"]["handle"].as_str().unwrap();
        let tools = invoke(
            "mcp.transport.call",
            json!({"handle":handle,"action":"list_tools"}),
        );
        assert_eq!(tools["ok"], true, "{tools}");
        assert_eq!(tools["data"]["tools"][0]["name"], "lookup");
        let closed = invoke("mcp.transport.close", json!({"handle":handle}));
        assert_eq!(closed["data"]["closed"], true);
        server.join().unwrap();
    }
}

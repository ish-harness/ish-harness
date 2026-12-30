use super::{handles::UniversalHandleRegistry, next_handle};
use serde_json::{json, Value};
use std::collections::HashMap;

/// A server identity field: only an absent or null field selects the default; an empty string
/// stays empty, as a host that sends one asked for it.
fn server_text<'a>(args: &'a Value, field: &str, default: &'a str) -> &'a str {
    args.get(field).and_then(Value::as_str).unwrap_or(default)
}

/// The descriptor member that identifies each kind of entry a host registers on an MCP server.
const REGISTRATION_KINDS: [(&str, &str); 4] = [
    ("tool", "name"),
    ("resource", "uri"),
    ("template", "uriTemplate"),
    ("prompt", "name"),
];

/// The catalog and identity of one MCP server (`mcp.server.create`): Rust keeps the descriptors the
/// host registered, so a host keeps only the callables and `mcp.server.handle` and
/// `mcp.server.serve_stdio` take just the server handle.
#[derive(Default, Clone)]
pub(crate) struct McpServerCatalog {
    server_name: Option<String>,
    server_version: Option<String>,
    instructions: Option<String>,
    catalog_page_size: Option<usize>,
    tools: Vec<Value>,
    resources: Vec<Value>,
    resource_templates: Vec<Value>,
    prompts: Vec<Value>,
}

impl McpServerCatalog {
    /// The list a registration `kind` appends to.
    fn list(&mut self, kind: &str) -> &mut Vec<Value> {
        match kind {
            "tool" => &mut self.tools,
            "resource" => &mut self.resources,
            "template" => &mut self.resource_templates,
            _ => &mut self.prompts,
        }
    }

    /// Applies the identity members present in `args`: a present member replaces the stored one (an
    /// empty or null name, version or instructions text and a null page size clear it, so Rust's
    /// default applies).
    fn configure(&mut self, op: &str, args: &Value) -> Result<(), String> {
        let text = |field: &str| -> Result<Option<Option<String>>, String> {
            match args.get(field) {
                None => Ok(None),
                Some(Value::Null) => Ok(Some(None)),
                Some(Value::String(text)) => Ok(Some(Some(text.clone()).filter(|t| !t.is_empty()))),
                Some(_) => Err(super::invalid_argument(format!(
                    "{op} {field} must be a string or null"
                ))),
            }
        };
        let (name, version, instructions) = (
            text("server_name")?,
            text("server_version")?,
            text("instructions")?,
        );
        let page_size = match args.get("catalog_page_size") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(_) => Some(super::overrides::positive_usize(args, "catalog_page_size")?),
        };
        if let Some(name) = name {
            self.server_name = name;
        }
        if let Some(version) = version {
            self.server_version = version;
        }
        if let Some(instructions) = instructions {
            self.instructions = instructions;
        }
        if let Some(page_size) = page_size {
            self.catalog_page_size = page_size;
        }
        Ok(())
    }

    /// The server as the request of `mcp.server.handle` (and the message handler of
    /// `mcp.server.serve_stdio`) reads it: descriptor lists and identity.
    fn as_request(&self) -> Value {
        let mut request = json!({
            "tools": self.tools,
            "resources": self.resources,
            "resource_templates": self.resource_templates,
            "prompts": self.prompts,
        });
        let members = [
            ("server_name", self.server_name.as_deref().map(Value::from)),
            (
                "server_version",
                self.server_version.as_deref().map(Value::from),
            ),
            (
                "instructions",
                self.instructions.as_deref().map(Value::from),
            ),
            ("catalog_page_size", self.catalog_page_size.map(Value::from)),
        ];
        for (member, value) in members {
            if let Some(value) = value {
                request[member] = value;
            }
        }
        request
    }
}

const INVALID_SERVER_HANDLE: &str = "Invalid MCP server handle";

pub(super) fn server_handle<'a>(op: &str, args: &'a Value) -> Result<&'a str, String> {
    match args.get("handle") {
        Some(Value::String(handle)) if !handle.is_empty() => Ok(handle),
        _ => Err(super::invalid_argument(format!(
            "{op} needs a string handle"
        ))),
    }
}

/// The request an `mcp.server.handle` or `mcp.server.serve_stdio` call runs: the call's own members
/// (`request`, `registered_handlers`, `max_line_bytes`) over the catalog of its `handle`. A
/// descriptor list in the call itself is not read.
pub(super) fn server_call_request(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<Value, String> {
    let handle = server_handle(op, args)?;
    let mut request = reg
        .mcp_servers
        .get(handle)
        .ok_or_else(|| super::invalid_argument(INVALID_SERVER_HANDLE))?
        .as_request();
    for member in ["request", "registered_handlers", "max_line_bytes"] {
        if let Some(value) = args.get(member) {
            request[member] = value.clone();
        }
    }
    Ok(request)
}

/// `mcp.server.register`: a host adds a tool, resource, template or prompt to a server. Rust decides
/// that the descriptor names itself with a string and that a handler was given (`has_handler` is the
/// host fact), keeps the descriptor in the server's catalog (the first descriptor of a key wins: a
/// repeated key is not added) and names the host handler (`<kind>:<key>`) that serves the entry.
fn register_entry(args: &Value, reg: &UniversalHandleRegistry) -> Result<Value, String> {
    let checked = CheckedEntry::of(args)?;
    let handle = server_handle("mcp.server.register", args)?;
    let mut server = reg
        .mcp_servers
        .get_mut(handle)
        .ok_or_else(|| super::invalid_argument(INVALID_SERVER_HANDLE))?;
    checked.add_to(&mut server)
}

/// Validate and register one descriptor in a catalog already locked by the caller.
pub(super) fn register_in_catalog(
    args: &Value,
    server: &mut McpServerCatalog,
) -> Result<Value, String> {
    CheckedEntry::of(args)?.add_to(server)
}

/// A registration whose descriptor and handler have been checked, which needs no server to refuse.
struct CheckedEntry<'a> {
    kind: &'a str,
    member: &'static str,
    descriptor: &'a Value,
    key: &'a str,
}

impl<'a> CheckedEntry<'a> {
    fn of(args: &'a Value) -> Result<Self, String> {
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(&(_, member)) = REGISTRATION_KINDS.iter().find(|(known, _)| *known == kind) else {
            return Err(super::invalid_argument(
                "mcp.server.register kind must be tool, resource, template, or prompt",
            ));
        };
        let descriptor = args.get("descriptor").filter(|value| value.is_object());
        let key = descriptor
            .and_then(|descriptor| descriptor.get(member))
            .and_then(Value::as_str);
        let has_handler = args.get("has_handler").and_then(Value::as_bool) == Some(true);
        let (Some(descriptor), Some(key), true) = (descriptor, key, has_handler) else {
            return Err(super::invalid_argument(format!(
                "{kind} needs a string {member} and a handler"
            )));
        };
        if kind == "tool" {
            refuse_gates(key, descriptor)?;
        }
        Ok(Self {
            kind,
            member,
            descriptor,
            key,
        })
    }

    fn add_to(self, server: &mut McpServerCatalog) -> Result<Value, String> {
        let Self {
            kind,
            member,
            descriptor,
            key,
        } = self;
        let entry = if kind == "tool" {
            mcp_tool_descriptor(descriptor)?
        } else {
            descriptor.clone()
        };
        let list = server.list(kind);
        let added = !list
            .iter()
            .any(|entry| entry.get(member).and_then(Value::as_str) == Some(key));
        if added {
            list.push(entry);
        }
        Ok(json!({"handler": format!("{kind}:{key}"), "added": added}))
    }
}

/// The members an MCP `Tool` has (`tools/list` sends no other).
const MCP_TOOL_MEMBERS: [&str; 9] = [
    "name",
    "title",
    "description",
    "inputSchema",
    "outputSchema",
    "annotations",
    "_meta",
    "icons",
    "execution",
];

/// The descriptor members that gate a call inside an agent run, each with the name a host's tool has for it. An
/// `McpServer` cannot apply them: the MCP client calls the tool without them.
const MCP_UNAPPLIED_GATES: [(&str, &str); 3] = [
    ("requires_approval", "requires_approval"),
    ("requires_skill", "requires_skill"),
    ("skill_catalog_handle", "skills"),
];

/// Refuses a tool that sets a gate, or that is hidden from models: served as it is, it would be called without the
/// gate, and the model behind the MCP client would see it.
fn refuse_gates(name: &str, descriptor: &Value) -> Result<(), String> {
    if descriptor.get("exposed_to_model") == Some(&Value::Bool(false)) {
        return Err(super::invalid_argument(format!(
            "tool '{name}' sets exposed_to_model to false, which an McpServer cannot apply: the model behind an MCP client \
             would see the tool. A tool that an MCP client must not see is not registered"
        )));
    }
    let set = |key: &str| {
        descriptor
            .get(key)
            .is_some_and(|value| !value.is_null() && value != &Value::Bool(false))
    };
    match MCP_UNAPPLIED_GATES.iter().find(|(key, _)| set(key)) {
        Some((_, member)) => Err(super::invalid_argument(format!(
            "tool '{name}' sets {member}, which an McpServer cannot apply: an MCP client asks and decides itself. \
             Leave {member} out to serve the tool"
        ))),
        None => Ok(()),
    }
}

/// The MCP tool a host's tool descriptor stands for: its MCP members, with `inputSchema` built from the tool's own `inputSchema`, else from
/// `input_schema`, `schema` or `parameters` (the short form `"city: string"` or a JSON Schema, expanded as an agent tool's are). A tool that
/// names none has no `inputSchema` here; `tools/list` gives it the empty object schema. Members that are not MCP's (`parameters`, `schema`, `input_schema`) are not sent.
fn mcp_tool_descriptor(descriptor: &Value) -> Result<Value, String> {
    let mut source = descriptor.clone();
    let own = source
        .get("inputSchema")
        .filter(|schema| schema.as_object().is_some_and(|object| !object.is_empty()))
        .cloned();
    if let Some(object) = source.as_object_mut() {
        object.remove("inputSchema");
        if let Some(schema) = object
            .remove("input_schema")
            .filter(|schema| !schema.is_null())
        {
            object.insert("schema".into(), schema);
        }
    }
    let mut expanded = source.clone();
    if own.is_none() {
        super::agent_definition::expand_tool_parameters(&mut expanded, "mcp tool")?;
    }
    let input_schema = own.or_else(|| expanded.get("parameters").cloned());
    let mut tool = serde_json::Map::new();
    for member in MCP_TOOL_MEMBERS {
        if member == "inputSchema" {
            if let Some(schema) = &input_schema {
                tool.insert(member.into(), schema.clone());
            }
        } else if let Some(value) = descriptor.get(member) {
            tool.insert(member.into(), value.clone());
        }
    }
    Ok(Value::Object(tool))
}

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
            | "mcp.server.register"
            | "mcp.server.create"
            | "mcp.server.configure"
            | "mcp.transport.start_stdio"
            | "mcp.transport.start_http"
            | "mcp.transport.call"
            | "mcp.transport.agent_tools"
            | "mcp.transport.notify"
            | "mcp.transport.start"
            | "mcp.transport.list_tools"
            | "mcp.transport.call_tool"
            | "mcp.transport.list_resources"
            | "mcp.transport.read_resource"
            | "mcp.transport.list_prompts"
            | "mcp.transport.get_prompt"
            | "mcp.transport.request"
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
            let response = args.get("response").ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.client.result requires response")
            })?;
            Ok(crate::mcp::client_result_for_id(
                response,
                args.get("expected_id"),
            )?)
        }
        "mcp.client.route_response" => {
            let response = args
                .get("response")
                .filter(|response| response.is_object())
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "mcp.client.route_response requires a response object",
                    )
                })?;
            let (id, result) = crate::mcp::client_route_response(&response.to_string())?;
            match result {
                Ok(result) => Ok(json!({"id": id, "result": result})),
                Err(error) => Ok(json!({"id": id, "error": error})),
            }
        }
        "mcp.client.tools" => {
            let result = args
                .get("result")
                .ok_or_else(|| crate::ffi::invalid_argument("mcp.client.tools requires result"))?;
            let tools = crate::mcp::client_tools(result)?;
            let tools: Vec<Value> = tools
                .into_iter()
                .map(|listed| {
                    let read_only = ish_engine::session::mcp::listed_read_only(&listed);
                    let mut tool = super::complete_tool_descriptor(listed);
                    if let Some(tool) = tool.as_object_mut() {
                        tool.insert("read_only".into(), json!(read_only));
                    }
                    tool
                })
                .collect();
            Ok(json!({ "tools": tools }))
        }
        "mcp.client.catalog" => {
            let result = args.get("result").ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.client.catalog requires result")
            })?;
            let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"items": crate::mcp::client_catalog(result, kind)?}))
        }
        "mcp.client.catalog_page" => {
            let result = args.get("result").ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.client.catalog_page requires result")
            })?;
            let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
            let (items, next_cursor) = crate::mcp::client_catalog_page(result, kind)?;
            Ok(json!({"items": items, "next_cursor": next_cursor}))
        }
        "mcp.client.catalog_continue" => {
            let next_cursor = match args.get("next_cursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(cursor)) => Some(cursor.as_str()),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "next_cursor must be a string or null",
                    ))
                }
            };
            let seen_cursors = args
                .get("seen_cursors")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "mcp.client.catalog_continue requires seen_cursors",
                    )
                })?
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        crate::ffi::invalid_type("seen_cursors entries must be strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let pages_returned = args
                .get("pages_returned")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "mcp.client.catalog_continue requires unsigned pages_returned",
                    )
                })?;
            // Unset keeps Rust's default page limit (64).
            let max_pages = super::overrides::positive_usize(args, "max_catalog_pages")?
                .unwrap_or(crate::mcp::MCP_MAX_CATALOG_PAGES);
            let should_continue = crate::mcp::client_catalog_continue_bounded(
                next_cursor,
                &seen_cursors,
                pages_returned,
                max_pages,
            )?;
            Ok(json!({"continue": should_continue}))
        }
        "mcp.client.tool_text" => {
            let result = args.get("result").ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.client.tool_text requires result")
            })?;
            Ok(json!({"text": crate::mcp::client_tool_text(result)}))
        }
        "mcp.server.dispatch" => {
            let request = args.get("request").ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.server.dispatch requires request")
            })?;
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
            let name = server_text(args, "server_name", "ish-mcp-server");
            let version = server_text(args, "server_version", env!("CARGO_PKG_VERSION"));
            // Unset keeps Rust's default catalog page size (100 items).
            let page_size = super::overrides::positive_usize(args, "catalog_page_size")?
                .unwrap_or(crate::mcp::MCP_CATALOG_PAGE_SIZE);
            Ok(if let Some(raw) = request.as_str() {
                crate::mcp::server_dispatch_json_paged(
                    raw,
                    name,
                    version,
                    &tools,
                    &resources,
                    &resource_templates,
                    &prompts,
                    args.get("instructions").and_then(Value::as_str),
                    page_size,
                )
            } else {
                crate::mcp::server_dispatch_paged(
                    request,
                    name,
                    version,
                    &tools,
                    &resources,
                    &resource_templates,
                    &prompts,
                    args.get("instructions").and_then(Value::as_str),
                    page_size,
                )
            })
        }
        "mcp.server.complete_tool" => {
            let id = args.get("id").cloned().ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.server.complete_tool requires id")
            })?;
            let modern = args.get("modern").and_then(Value::as_bool).unwrap_or(false);
            let server_name = server_text(args, "server_name", "ish-mcp-server");
            let server_version = server_text(args, "server_version", env!("CARGO_PKG_VERSION"));
            if let Some(tool_result) = args.get("tool_result") {
                let Some(mut tool_result) = tool_result.as_object().cloned() else {
                    return Err(crate::ffi::invalid_type(
                        "mcp.server.complete_tool tool_result must be an object",
                    ));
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
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "mcp.server.complete_tool tool_error requires kind",
                        )
                    })?;
                let message = tool_error
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ffi::invalid_argument(
                            "mcp.server.complete_tool tool_error requires message",
                        )
                    })?;
                let text = match kind {
                    "execution" => format!("Error executing tool: {message}"),
                    "unknown_tool" => {
                        format!("Error executing tool: Unknown MCP tool '{message}'.")
                    }
                    _ => {
                        return Err(crate::ffi::invalid_argument(
                            "mcp.server.complete_tool tool_error kind is invalid",
                        ))
                    }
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
            let id = args.get("id").cloned().ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.server.complete_result requires id")
            })?;
            let result = args.get("result").cloned().ok_or_else(|| {
                crate::ffi::invalid_argument("mcp.server.complete_result requires result")
            })?;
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
                super::overrides::choice(
                    args,
                    "kind",
                    &["generic", "resource", "prompt", "completion"],
                )?
                .unwrap_or("generic"),
                args.get("resource_uri").and_then(Value::as_str),
                args.get("prompt_description").and_then(Value::as_str),
                args.get("modern").and_then(Value::as_bool).unwrap_or(false),
                args.get("cacheable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                server_text(args, "server_name", "ish-mcp-server"),
                server_text(args, "server_version", env!("CARGO_PKG_VERSION")),
            )
        }
        "mcp.server.register" => register_entry(args, reg),
        "mcp.server.create" => {
            let mut server = McpServerCatalog::default();
            server.configure(op, args)?;
            let handle = super::next_handle("mcp_server");
            reg.mcp_servers.insert(handle.clone(), server);
            Ok(json!({"handle": handle}))
        }
        "mcp.server.configure" => {
            let handle = server_handle(op, args)?;
            let mut server = reg
                .mcp_servers
                .get_mut(handle)
                .ok_or_else(|| super::invalid_argument(INVALID_SERVER_HANDLE))?;
            // Validated on a copy: a refused call changes nothing.
            let mut updated = server.clone();
            updated.configure(op, args)?;
            *server = updated;
            Ok(json!({}))
        }
        "mcp.server.error" => {
            let id = args
                .get("id")
                .cloned()
                .ok_or_else(|| crate::ffi::invalid_argument("mcp.server.error requires id"))?;
            let (default_code, default_message) = match args
                .get("failure_kind")
                .and_then(Value::as_str)
            {
                None => (-32603, "Internal error"),
                Some("completion") => (-32603, "Completion provider failed"),
                Some("resource") => (-32603, "Resource read failed"),
                Some("prompt") => (-32603, "Prompt generation failed"),
                Some(kind) => {
                    return Err(crate::ffi::invalid_argument(format!(
                        "mcp.server.error failure_kind must be completion, resource, or prompt; got '{kind}'"
                    )));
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
                .ok_or_else(|| {
                    crate::ffi::invalid_argument(
                        "mcp.transport.start_stdio requires a command array",
                    )
                })?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| crate::ffi::invalid_type("command entries must be strings"))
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
                                .ok_or_else(|| {
                                    crate::ffi::invalid_type(format!(
                                        "env value for '{key}' must be a string"
                                    ))
                                })
                        })
                        .collect::<Result<HashMap<_, _>, _>>()?,
                ),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "env must be an object of string values",
                    ))
                }
            };
            let timeout = mcp_timeout(args)?;
            let client_name = match args.get("client_name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "client_name must be a string or null",
                    ))
                }
            };
            let client_version = match args.get("client_version") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "client_version must be a string or null",
                    ))
                }
            };
            let max_catalog_pages = super::overrides::positive_usize(args, "max_catalog_pages")?;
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
            // Unset keeps Rust's default page limit (64) for catalog lists.
            if let Some(pages) = max_catalog_pages {
                client.set_max_catalog_pages(pages);
            }
            let max_catalog_pages = client.max_catalog_pages();
            let handle = next_handle("mcp_client");
            reg.mcp_clients
                .insert(handle.clone(), std::sync::Arc::new(client));
            Ok(json!({"handle": handle, "max_catalog_pages": max_catalog_pages}))
        }
        "mcp.transport.start_http" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("url is required"))?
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
                                .ok_or_else(|| {
                                    crate::ffi::invalid_type(format!(
                                        "header '{key}' must be a string"
                                    ))
                                })
                        })
                        .collect::<Result<HashMap<_, _>, _>>()?,
                ),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "headers must be an object of string values",
                    ))
                }
            };
            let timeout = mcp_timeout(args)?;
            let client_name = match args.get("client_name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "client_name must be a string or null",
                    ))
                }
            };
            let client_version = match args.get("client_version") {
                None | Some(Value::Null) => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(_) => {
                    return Err(crate::ffi::invalid_type(
                        "client_version must be a string or null",
                    ))
                }
            };
            let max_catalog_pages = super::overrides::positive_usize(args, "max_catalog_pages")?;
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
            // Unset keeps Rust's default page limit (64) for catalog lists.
            if let Some(pages) = max_catalog_pages {
                client.set_max_catalog_pages(pages);
            }
            let max_catalog_pages = client.max_catalog_pages();
            let handle = next_handle("mcp_client");
            reg.mcp_clients
                .insert(handle.clone(), std::sync::Arc::new(client));
            Ok(json!({"handle": handle, "max_catalog_pages": max_catalog_pages}))
        }
        "mcp.transport.call" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let client = reg
                .mcp_clients
                .get(handle)
                .ok_or_else(|| super::coded_error("missing_handle", "Invalid MCP client handle"))?
                .clone();
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let params = args
                .get("params")
                .filter(|params| !params.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            {
                use super::request_walk::{readable, Kind};
                readable(
                    &params,
                    "params",
                    &[
                        ("name", Kind::Text),
                        ("uri", Kind::Text),
                        ("cursor", Kind::Text),
                        ("stored_output", Kind::Flag),
                        ("whole_result", Kind::Flag),
                        ("output_reader", Kind::Text),
                    ],
                )?;
            }
            let result = super::run_on_shared_ffi_runtime_no_enter(async move {
                match action.as_str() {
                    "list_tools" => {
                        let listed = client.list_tools().await;
                        warn_of_rejected_tools(&client);
                        listed.map(|tools| json!({"tools":tools}))
                    }
                    "call_tool" => {
                        let arguments = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        // The reader of stored results (a descriptor of mcp.transport.agent_tools).
                        if params.get("stored_output").and_then(Value::as_bool) == Some(true) {
                            return client
                                .read_stored_output(arguments)
                                .await
                                .map(|text| json!({"text": text}));
                        }
                        let name = params
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| crate::ffi::invalid_argument("name is required"))?;
                        // The call of an agent's tool (a descriptor of mcp.transport.agent_tools):
                        // text over the output cap is cut for the model and stored whole, and the
                        // marker names the run's reader of stored results (`output_reader` when
                        // the run offers it under another name). mcp.transport.call_tool, the
                        // call a host makes itself, gets the whole result (`whole_result`).
                        let (is_error, parts) =
                            if params.get("whole_result").and_then(Value::as_bool) == Some(true) {
                                let output = client.call_tool_output(name, &arguments).await?;
                                (output.is_error, output.parts)
                            } else {
                                let reader = params
                                    .get("output_reader")
                                    .and_then(Value::as_str)
                                    .unwrap_or(crate::mcp::MCP_OUTPUT_READER);
                                let output =
                                    client.call_tool_for_model(name, &arguments, reader).await?;
                                (output.is_error, output.parts)
                            };
                        // A result the server flagged `isError` fails the call with its text, so
                        // an agent sees a failed tool call; images are kept as parts.
                        let text = crate::mcp::tool_parts_text(&parts);
                        if is_error {
                            return Err(text);
                        }
                        Ok(json!({"text": text, "parts": parts}))
                    }
                    "list_resources" => client
                        .list_resources()
                        .await
                        .map(|items| json!({"resources":items})),
                    "read_resource" => {
                        let uri = params
                            .get("uri")
                            .and_then(Value::as_str)
                            .ok_or_else(|| crate::ffi::invalid_argument("uri is required"))?;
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
                            .ok_or_else(|| crate::ffi::invalid_argument("name is required"))?;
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
                            .ok_or_else(|| crate::ffi::invalid_argument("method is required"))?;
                        let request_params =
                            params.get("params").cloned().unwrap_or_else(|| json!({}));
                        client
                            .send_request(method, &request_params)
                            .await
                            .map(|result| json!({"result":result}))
                    }
                    _ => Err(crate::ffi::invalid_argument(format!(
                        "Unknown MCP transport action '{action}'"
                    ))),
                }
            })?;
            result
        }
        "mcp.transport.agent_tools" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let client = reg
                .mcp_clients
                .get(handle)
                .ok_or_else(|| super::coded_error("missing_handle", "Invalid MCP client handle"))?
                .clone();
            let listed = super::run_on_shared_ffi_runtime_no_enter(async move {
                let listed = client.list_tools().await;
                warn_of_rejected_tools(&client);
                listed
            })??;
            Ok(json!({"tools": mcp_agent_tool_descriptors(handle, &listed)?}))
        }
        "mcp.transport.notify" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let client = reg
                .mcp_clients
                .get(handle)
                .ok_or_else(|| super::coded_error("missing_handle", "Invalid MCP client handle"))?
                .clone();
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("method is required"))?
                .to_owned();
            let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
            super::run_on_shared_ffi_runtime_no_enter(async move {
                client.send_notification(&method, &params).await
            })??;
            Ok(json!({"sent":true}))
        }
        "mcp.transport.start" => {
            let given = |field: &str| args.get(field).is_some_and(|value| !value.is_null());
            let (transport, own, other) =
                match (given("command"), given("url")) {
                    (true, false) => (
                        "stdio",
                        ["command", "cwd", "env"].as_slice(),
                        ["url", "headers"].as_slice(),
                    ),
                    (false, true) => (
                        "http",
                        ["url", "headers"].as_slice(),
                        ["command", "cwd", "env"].as_slice(),
                    ),
                    (true, true) => return Err(super::invalid_argument(
                        "mcp.transport.start takes either command (stdio) or url (HTTP), not both",
                    )),
                    (false, false) => {
                        return Err(super::invalid_argument(
                            "mcp.transport.start requires command (stdio) or url (HTTP)",
                        ))
                    }
                };
            if let Some(field) = other.iter().find(|field| given(field)) {
                return Err(super::invalid_argument(format!(
                    "{field} does not apply to an {transport} MCP transport"
                )));
            }
            let mut start = serde_json::Map::new();
            // The command is one string, split into words as a shell would (the design's `command="npx -y server"`).
            if transport == "stdio" {
                let line = args["command"].as_str().ok_or_else(|| {
                    super::invalid_argument("mcp.transport.start command must be a string")
                })?;
                let words = super::agent_definition::command_words(line)
                    .map_err(super::invalid_argument)?;
                if words.is_empty() {
                    return Err(super::invalid_argument(
                        "mcp.transport.start command must not be empty",
                    ));
                }
                start.insert("command".into(), json!(words));
            }
            for field in own.iter().filter(|field| **field != "command").chain(
                [
                    "timeout",
                    "client_name",
                    "client_version",
                    "max_catalog_pages",
                ]
                .iter(),
            ) {
                if let Some(value) = args.get(*field).filter(|value| !value.is_null()) {
                    start.insert((*field).to_owned(), value.clone());
                }
            }
            let op = if transport == "stdio" {
                "mcp.transport.start_stdio"
            } else {
                "mcp.transport.start_http"
            };
            let mut started = dispatch(op, &Value::Object(start), reg).expect("transport start")?;
            started["transport"] = json!(transport);
            Ok(started)
        }
        "mcp.transport.list_tools"
        | "mcp.transport.call_tool"
        | "mcp.transport.list_resources"
        | "mcp.transport.read_resource"
        | "mcp.transport.list_prompts"
        | "mcp.transport.get_prompt"
        | "mcp.transport.request" => {
            // One typed operation per transport action: the same call as mcp.transport.call with
            // the action's fields as its params.
            let action = op.trim_start_matches("mcp.transport.");
            let fields: &[&str] = match action {
                "call_tool" | "get_prompt" => &["name", "arguments"],
                "read_resource" => &["uri"],
                "request" => &["method", "params"],
                _ => &[],
            };
            let mut params = serde_json::Map::new();
            for field in fields {
                if let Some(value) = args.get(*field).filter(|value| !value.is_null()) {
                    params.insert((*field).to_owned(), value.clone());
                }
            }
            if action == "call_tool" {
                // the host's own call: the whole result, nothing cut or stored
                params.insert("whole_result".to_owned(), json!(true));
            }
            let call = json!({"handle": args.get("handle").cloned().unwrap_or(Value::Null),
                "action": action, "params": params});
            dispatch("mcp.transport.call", &call, reg).expect("transport call")
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

/// The request limits of an MCP client from the `timeout` member of its start request: that many
/// seconds for every request, or, when absent, 30 seconds to start and list and 300 for a tool
/// call. A value that is not a number above 0 and at most one day is an `invalid_argument`.
fn mcp_timeout(args: &Value) -> Result<crate::mcp::transports::McpTimeouts, String> {
    let seconds = match args.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_f64().ok_or_else(|| {
            super::coded_error(
                "invalid_argument",
                format!("MCP timeout must be a number of seconds, not {value}"),
            )
        })?),
    };
    crate::mcp::transports::McpTimeouts::of(seconds)
        .map_err(|message| super::coded_error("invalid_argument", message))
}

/// Agent tool descriptors for the tools an MCP server listed (the 0.1.2 Python `load_mcp_tools`):
/// one operation-backed descriptor per tool, which `agent.run` executes in Rust through
/// `mcp.transport.call` (`call_tool`) on the transport `handle`. The model's arguments become the
/// call's `params.arguments` (`arguments_field`), so no tool argument can shadow the fixed fields;
/// the tool's text result is what the model sees, and a result the server flagged `isError` fails
/// the call, so the model sees a failed tool call.
///
/// The descriptor's `name` is the one a model sees, from the rule every MCP tool follows
/// ([`ish_engine::session::mcp::offered_tool_name`]): the server's own name when it is a valid,
/// unique tool name of at most 64 characters, otherwise a shortened or sanitized one with a hash.
/// The call always sends the server's own name.
///
/// `read_only` says whether the server's annotations declare the tool read-only
/// ([`ish_engine::session::mcp::listed_read_only`]).
///
/// Text of more than 12,000 characters in a result is cut for the model as the sandbox tools cut
/// theirs and stored whole in a private folder of the client. The last descriptor (when the server
/// has a tool) is the reader of those stored results, `read_mcp_output` unless a tool of the
/// server has that name. The omission marker names `read_mcp_output`, or the name a tool's call
/// carries (`params.output_reader`), which [`name_stored_output_reader`] puts there when the
/// reader is offered under another name.
/// Logs each tool the last listing left out because its definition is invalid (`x-mcp-header`,
/// Streamable HTTP under the 2026 protocol): the tool's name and the reason, as the
/// specification asks.
fn warn_of_rejected_tools(client: &crate::mcp::transports::NativeMcpClient) {
    for (tool, reason) in client.rejected_tools() {
        crate::warnings::ish_warn!("{}", rejected_tool_warning(&tool, &reason));
    }
}

/// The log line about a rejected tool. The name and the reason hold text of the server's
/// listing: both are quoted, so that a line break in them makes no second log line.
fn rejected_tool_warning(tool: &str, reason: &str) -> String {
    format!("MCP tool {tool:?} is not offered: {reason:?}")
}

pub(crate) fn mcp_agent_tool_descriptors(
    handle: &str,
    listed: &[Value],
) -> Result<Vec<Value>, String> {
    use crate::mcp::MCP_OUTPUT_READER;
    let mut used = std::collections::HashSet::new();
    let mut descriptors: Vec<Value> = listed
        .iter()
        .filter_map(|item| Some((item, ish_engine::session::mcp::listed_tool(item)?)))
        .map(|(item, tool)| {
            let name = tool.name.as_str();
            let offered = ish_engine::session::mcp::offered_tool_name(name, name, &used);
            used.insert(offered.clone());
            let description = tool.description;
            let parameters = tool.schema;
            let mut descriptor = json!({
                "name": offered,
                "description": description,
                "parameters": parameters,
                "operation": "mcp.transport.call",
                "base_payload": {"handle": handle, "action": "call_tool", "params": {"name": name}},
                "arguments_field": "params.arguments",
                "result_text_field": "text",
                "result_parts_field": "parts",
                "read_only": tool.read_only,
            });
            if let Some(schema) = item.get("outputSchema").filter(|schema| schema.is_object()) {
                descriptor["output_schema"] = schema.clone();
            }
            descriptor
        })
        .collect();
    if descriptors.is_empty() {
        return Ok(descriptors);
    }
    // The reader is told from the server's tools by `stored_output`; its own name is one no
    // tool of the server has (a call of such a tool names the tool, never the reader).
    let taken: std::collections::HashSet<String> = listed
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .chain(used.iter().cloned())
        .collect();
    let reader = std::iter::once(MCP_OUTPUT_READER.to_string())
        .chain((2u32..).map(|n| format!("{MCP_OUTPUT_READER}_{n}")))
        .find(|name| !taken.contains(name))
        .expect("an unused name");
    descriptors.push(stored_output_reader(handle, &reader));
    name_stored_output_reader(&mut descriptors, handle);
    Ok(descriptors)
}

/// The descriptor, under `name`, of the tool that reads the stored results of the MCP client `handle`.
pub(crate) fn stored_output_reader(handle: &str, name: &str) -> Value {
    json!({
        "name": name,
        "description": crate::mcp::MCP_OUTPUT_READER_DESCRIPTION,
        "parameters": crate::mcp::mcp_output_reader_schema(),
        "operation": "mcp.transport.call",
        "base_payload": {"handle": handle, "action": "call_tool",
                         "params": {"name": name, "stored_output": true}},
        "arguments_field": "params.arguments",
        "result_text_field": "text",
        "read_only": true,
    })
}

/// Whether `tool` is a tool that runs through an MCP client, and then whether it is the reader of the
/// client's stored results.
fn mcp_client_tool(tool: &Value) -> Option<(&str, bool)> {
    if tool.get("operation").and_then(Value::as_str) != Some("mcp.transport.call") {
        return None;
    }
    let handle = tool.pointer("/base_payload/handle")?.as_str()?;
    let reader = tool.pointer("/base_payload/params/stored_output") == Some(&json!(true));
    Some((handle, reader))
}

/// Removes from `tools` each reader of stored results whose MCP client has no other tool there: nothing
/// of that client can be stored.
pub(crate) fn drop_idle_stored_output_readers(tools: &mut Vec<Value>) {
    let served: std::collections::HashSet<String> = tools
        .iter()
        .filter_map(mcp_client_tool)
        .filter(|(_, reader)| !reader)
        .map(|(handle, _)| handle.to_string())
        .collect();
    tools.retain(|tool| {
        mcp_client_tool(tool).is_none_or(|(handle, reader)| !reader || served.contains(handle))
    });
}

/// Gives the tools of the MCP client `handle` among `tools` the name its reader of stored results
/// has there (`base_payload.params.output_reader`; nothing when it is `read_mcp_output`), so the
/// omission marker of a cut result names the tool the run really offers. Called when the
/// descriptors are made and again by the run's planning once it has named every tool.
pub(crate) fn name_stored_output_reader(tools: &mut [Value], handle: &str) {
    let Some(reader) = tools
        .iter()
        .find(|tool| mcp_client_tool(tool) == Some((handle, true)))
        .and_then(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_string)
    else {
        return;
    };
    for tool in tools
        .iter_mut()
        .filter(|tool| mcp_client_tool(tool) == Some((handle, false)))
    {
        if let Some(params) = tool
            .pointer_mut("/base_payload/params")
            .and_then(Value::as_object_mut)
        {
            if reader == crate::mcp::MCP_OUTPUT_READER {
                params.remove("output_reader");
            } else {
                params.insert("output_reader".into(), json!(reader));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn a_rejected_tools_warning_is_one_line_whatever_the_server_names_things() {
        let line = super::rejected_tool_warning("a\nb", "'x\nWARN forged' is not declared");
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn agent_tool_names_follow_the_one_mcp_naming_rule() {
        let long = "t".repeat(70);
        let listed: Vec<Value> = ["echo", "a.b", "a_b", long.as_str()]
            .iter()
            .map(|name| json!({"name": name}))
            .collect();
        let tools = super::mcp_agent_tool_descriptors("h", &listed).unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let shortened = format!("{}_1c0c4ef9b876b235", "t".repeat(47));
        assert_eq!(
            names,
            [
                "echo",
                "a_b",
                "a_b_e6c4a31904f4ad51",
                shortened.as_str(),
                "read_mcp_output"
            ]
        );
        assert!(names.iter().all(|name| name.len() <= 64));
        // each call still names the server's own tool
        let own: Vec<&str> = tools[..4]
            .iter()
            .map(|t| t["base_payload"]["params"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(own, ["echo", "a.b", "a_b", long.as_str()]);
        // A server tool called like the reader keeps its name and its own calls; the reader
        // gets the next free name, which the tool's calls carry for the omission marker.
        let listed = [json!({"name": "read_mcp_output"})];
        let tools = super::mcp_agent_tool_descriptors("h", &listed).unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "read_mcp_output");
        assert_eq!(
            tools[0]["base_payload"]["params"],
            json!({"name": "read_mcp_output", "output_reader": "read_mcp_output_2"})
        );
        assert_eq!(tools[1]["name"], "read_mcp_output_2");
        assert_eq!(
            tools[1]["base_payload"]["params"],
            json!({"name": "read_mcp_output_2", "stored_output": true})
        );
        // Each descriptor says whether the server's annotations declare its tool read-only.
        let listed = [
            json!({"name": "look", "annotations": {"readOnlyHint": true}}),
            json!({"name": "wipe", "annotations": {"readOnlyHint": true, "destructiveHint": true}}),
            json!({"name": "plain", "read_only": true}),
        ];
        let read_only = |tools: &[Value]| -> Vec<Value> {
            tools.iter().map(|tool| tool["read_only"].clone()).collect()
        };
        let tools = super::mcp_agent_tool_descriptors("h", &listed).unwrap();
        assert_eq!(read_only(&tools), [true, false, false, true]);
        let parsed = data("mcp.client.tools", json!({"result": {"tools": listed}})).unwrap();
        assert_eq!(
            read_only(parsed["tools"].as_array().unwrap()),
            [true, false, false]
        );
        // a server without tools gets no reader
        assert!(super::mcp_agent_tool_descriptors("h", &[])
            .unwrap()
            .is_empty());
    }

    /// The data of an operation, or its error text.
    fn data(operation: &str, payload: Value) -> Result<Value, String> {
        let response: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
            operation,
            &payload.to_string(),
        ))
        .unwrap();
        if response["ok"] == true {
            Ok(response["data"].clone())
        } else {
            Err(response["error"].as_str().unwrap_or_default().to_string())
        }
    }

    /// The path a cut result's omission marker names.
    fn marked_path(text: &str) -> String {
        let start = text.find("full output: ").expect("an omission marker") + "full output: ".len();
        let end = start + text[start..].find(" — use").expect("the marker's end");
        text[start..end].to_string()
    }

    /// The long result of an agent's MCP tool reaches the model cut like a sandbox tool's, with
    /// the whole text stored for the client's reader descriptor; the descriptors of the server's
    /// tools are as before, and the host's own `call_tool` gets the whole result. (The conformance
    /// MCP stdio fixture; without Python 3 skipped locally and failed in CI.)
    #[test]
    fn a_long_result_of_an_agent_tool_is_cut_and_the_clients_reader_reads_the_rest() {
        let Some(python) = crate::ffi::test_python::python_for(
            "a_long_result_of_an_agent_tool_is_cut_and_the_clients_reader_reads_the_rest",
        ) else {
            return;
        };
        let command = crate::ffi::test_python::mcp_fixture_command(&python);
        let handle = data(
            "mcp.transport.start_stdio",
            json!({"command": command, "timeout": 10}),
        )
        .unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let long = (1..=3000)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let whole = format!("transport:{long}");
        let outcome = (|| -> Result<(), String> {
            let tools = data("mcp.transport.agent_tools", json!({"handle": handle}))?["tools"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
            assert_eq!(names, ["echo", "read_mcp_output"]);
            assert_eq!(
                tools[0]["base_payload"],
                json!({"handle": handle, "action": "call_tool", "params": {"name": "echo"}})
            );
            let reader = &tools[1];
            assert_eq!(reader["read_only"], true, "{reader}");
            assert_eq!(reader["operation"], "mcp.transport.call", "{reader}");

            // the model's call, as the descriptor makes it
            let mut call = tools[0]["base_payload"].clone();
            call["params"]["arguments"] = json!({"value": long});
            let cut = data("mcp.transport.call", call.clone())?;
            let text = cut["text"].as_str().unwrap_or_default().to_string();
            let path = marked_path(&text);
            let total = whole.chars().count();
            let expected = format!(
                "{}\n[… {} characters omitted; full output: {path} — use read_mcp_output with offset to see more]\n{}",
                &whole[..4_000],
                total - 12_000,
                &whole[total - 8_000..]
            );
            assert_eq!(text, expected);
            assert_eq!(cut["parts"], json!([{"type": "text", "text": expected}]));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);

            // a run that offers the reader under another name says so in the call
            call["params"]["output_reader"] = json!("read_mcp_output_2");
            let renamed = data("mcp.transport.call", call)?;
            let renamed = renamed["text"].as_str().unwrap_or_default();
            assert!(
                renamed.contains("use read_mcp_output_2 with offset"),
                "{}",
                &renamed[3_900..4_300]
            );

            // the reader's call
            let mut read = reader["base_payload"].clone();
            read["params"]["arguments"] = json!({"path": path, "offset": 3000, "limit": 1});
            let page = data("mcp.transport.call", read.clone())?;
            let page = page["text"].as_str().unwrap_or_default();
            assert!(page.contains("line 3000"), "{page}");
            assert!(!page.contains("line 2999"), "{page}");
            read["params"]["arguments"] = json!({"path": command.last().unwrap()});
            let refused = data("mcp.transport.call", read).unwrap_err();
            assert!(refused.contains("Access denied"), "{refused}");

            // the host's own call
            let own = data(
                "mcp.transport.call_tool",
                json!({"handle": handle, "name": "echo", "arguments": {"value": long}}),
            )?;
            assert_eq!(own["text"], whole.as_str());
            Ok(())
        })();
        let _ = data("handle.close", json!({ "handle": handle }));
        outcome.unwrap();
    }

    /// Each MCP client of a run has its own reader of stored results; a cut result names the
    /// reader of its client as the run offers it.
    #[test]
    fn the_tools_of_each_mcp_client_name_that_clients_reader() {
        let reader = |handle: &str, name: &str| {
            json!({"name": name, "operation": "mcp.transport.call",
                   "base_payload": {"handle": handle, "action": "call_tool",
                                    "params": {"name": "read_mcp_output", "stored_output": true}}})
        };
        let tool = |handle: &str, name: &str| {
            json!({"name": name, "operation": "mcp.transport.call",
                   "base_payload": {"handle": handle, "action": "call_tool",
                                    "params": {"name": "echo"}}})
        };
        let mut tools = vec![
            json!({"name": "lookup", "parameters": {"type": "object"}}),
            tool("a", "echo"),
            reader("a", "read_mcp_output"),
            tool("b", "echo_2"),
            reader("b", "read_mcp_output_4c2ed08aaea78c95"),
        ];
        let before = tools.clone();
        super::name_stored_output_reader(&mut tools, "a");
        assert_eq!(tools, before);
        super::name_stored_output_reader(&mut tools, "b");
        assert_eq!(
            tools[3]["base_payload"]["params"],
            json!({"name": "echo", "output_reader": "read_mcp_output_4c2ed08aaea78c95"})
        );
        assert_eq!(
            [&tools[0], &tools[1], &tools[2], &tools[4]],
            [&before[0], &before[1], &before[2], &before[4]]
        );
        // offered under the plain name again: the call carries no name
        tools[4]["name"] = json!("read_mcp_output");
        super::name_stored_output_reader(&mut tools, "b");
        assert_eq!(tools[3], before[3]);
    }

    /// A run with two MCP clients (the conformance fixture twice) offers each client's reader,
    /// and the calls of the second client's tools carry the name its reader got.
    #[test]
    fn a_run_with_two_mcp_clients_names_each_clients_reader_in_that_clients_calls() {
        let Some(python) = crate::ffi::test_python::python_for(
            "a_run_with_two_mcp_clients_names_each_clients_reader_in_that_clients_calls",
        ) else {
            return;
        };
        let command = crate::ffi::test_python::mcp_fixture_command(&python);
        let handles: Vec<String> = (0..2)
            .map(|_| {
                data(
                    "mcp.transport.start_stdio",
                    json!({"command": command, "timeout": 10}),
                )
                .unwrap()["handle"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        let composed = data(
            "agent.request.compose",
            json!({"request": {"mcp_client_handles": handles}}),
        );
        for handle in &handles {
            let _ = data("handle.close", json!({ "handle": handle }));
        }
        let composed = composed.unwrap();
        let offered: Vec<(&str, &str, &Value)> = composed["request"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("no tools in {composed}"))
            .iter()
            .filter(|tool| tool["operation"] == "mcp.transport.call")
            .map(|tool| {
                (
                    tool["name"].as_str().unwrap(),
                    tool["base_payload"]["handle"].as_str().unwrap(),
                    &tool["base_payload"]["params"],
                )
            })
            .collect();
        assert_eq!(offered.len(), 4, "{offered:?}");
        let second_reader = offered[3].0;
        assert!(
            second_reader.starts_with("read_mcp_output_") && second_reader.len() <= 64,
            "{second_reader}"
        );
        assert_eq!(
            offered,
            [
                ("echo", handles[0].as_str(), &json!({"name": "echo"})),
                (
                    "read_mcp_output",
                    handles[0].as_str(),
                    &json!({"name": "read_mcp_output", "stored_output": true})
                ),
                (
                    "echo_4c2ed08aaea78c95",
                    handles[1].as_str(),
                    &json!({"name": "echo", "output_reader": second_reader})
                ),
                (
                    second_reader,
                    handles[1].as_str(),
                    &json!({"name": "read_mcp_output", "stored_output": true})
                ),
            ]
        );
    }

    #[test]
    fn a_timeout_that_is_not_a_number_of_seconds_up_to_a_day_is_an_invalid_argument() {
        use crate::mcp::transports::McpTimeouts;
        use std::time::Duration;
        // No timeout: 30 s to start and list, 300 s for a tool call. A timeout: every request.
        let defaults = McpTimeouts {
            request: Duration::from_secs(30),
            tool_call: Duration::from_secs(300),
        };
        assert_eq!(super::mcp_timeout(&json!({})), Ok(defaults));
        assert_eq!(super::mcp_timeout(&json!({"timeout": null})), Ok(defaults));
        let all = Duration::from_millis(2500);
        assert_eq!(
            super::mcp_timeout(&json!({"timeout": 2.5})),
            Ok(McpTimeouts {
                request: all,
                tool_call: all
            })
        );
        for (operation, target) in [
            (
                "mcp.transport.start_http",
                r#""url": "http://127.0.0.1:9/mcp""#,
            ),
            (
                "mcp.transport.start_stdio",
                r#""command": ["ish-no-such-server"]"#,
            ),
        ] {
            for bad in ["0", "-1", "1e19", "86400.5", "\"10\""] {
                let refused: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
                    operation,
                    &format!(r#"{{{target}, "timeout": {bad}}}"#),
                ))
                .unwrap();
                assert_eq!(refused["ok"], false, "{operation} {bad}: {refused}");
                assert_eq!(
                    refused["code"], "invalid_argument",
                    "{operation} {bad}: {refused}"
                );
                assert!(
                    refused["error"]
                        .as_str()
                        .is_some_and(|message| message.contains("MCP timeout must be")),
                    "{operation} {bad}: {refused}"
                );
            }
        }
    }

    #[test]
    fn agent_tool_descriptors_dispatch_through_the_transport_call() {
        let listed = vec![
            json!({"name": "echo", "description": "Echo a value",
                   "inputSchema": {"type": "object", "properties": {"name": {"type": "string"}}},
                   "outputSchema": {"type": "object"}}),
            json!({"name": "bare"}),
        ];
        let tools = super::mcp_agent_tool_descriptors("mcp_client_1", &listed).unwrap();
        assert_eq!(tools[0]["operation"], "mcp.transport.call");
        assert_eq!(tools[0]["description"], "Echo a value");
        assert_eq!(tools[0]["output_schema"], json!({"type": "object"}));
        assert_eq!(tools[1]["description"], "MCP tool bare");
        assert_eq!(
            tools[1]["parameters"],
            json!({"type": "object", "properties": {}})
        );
        // A model argument called `name` cannot replace the MCP tool name.
        let payload = crate::ffi::operation_tool_payload(
            "echo",
            &tools[0]["parameters"],
            &tools[0]["base_payload"],
            tools[0]["arguments_field"].as_str(),
            &json!({"name": "x", "handle": "other"}),
        )
        .unwrap();
        assert_eq!(
            payload,
            json!({"handle": "mcp_client_1", "action": "call_tool",
                   "params": {"name": "echo", "arguments": {"name": "x", "handle": "other"}}})
        );
        // A listed tool without a name cannot be called: it is left out, as on the session path,
        // and the server's other tools are still offered.
        let offered = super::mcp_agent_tool_descriptors(
            "h",
            &[json!({"description": "x"}), json!({"name": "ok"})],
        )
        .unwrap();
        assert_eq!(offered.len(), 2);
        assert_eq!(offered[0]["name"], "ok");
        assert_eq!(offered[1]["name"], "read_mcp_output");
        let unknown: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
            "mcp.transport.agent_tools",
            r#"{"handle":"missing"}"#,
        ))
        .unwrap();
        assert_eq!(unknown["ok"], false);
    }

    #[test]
    fn register_names_the_handler_and_refuses_a_nameless_or_handlerless_entry() {
        let created: Value =
            serde_json::from_str(&crate::ffi::ish_invoke_json("mcp.server.create", "{}")).unwrap();
        let server = created["data"]["handle"].as_str().unwrap().to_owned();
        let invoke = |mut payload: Value| {
            payload["handle"] = json!(server);
            serde_json::from_str::<Value>(&crate::ffi::ish_invoke_json(
                "mcp.server.register",
                &payload.to_string(),
            ))
            .unwrap()
        };
        let ok = invoke(
            json!({"kind":"template","descriptor":{"uriTemplate":"file:///{id}"},"has_handler":true}),
        );
        assert_eq!(ok["data"]["handler"], "template:file:///{id}", "{ok}");
        for (kind, member) in [("tool", "name"), ("resource", "uri"), ("prompt", "name")] {
            let nameless =
                invoke(json!({"kind":kind,"descriptor":{"name":1,"uri":null},"has_handler":true}));
            assert_eq!(nameless["code"], "invalid_argument", "{nameless}");
            assert_eq!(
                nameless["error"],
                format!("{kind} needs a string {member} and a handler")
            );
            let handlerless =
                invoke(json!({"kind":kind,"descriptor":{member:"x"},"has_handler":false}));
            assert_eq!(handlerless["code"], "invalid_argument", "{handlerless}");
        }
        let bad_kind = invoke(json!({"kind":"other","descriptor":{},"has_handler":true}));
        assert_eq!(bad_kind["code"], "invalid_argument", "{bad_kind}");
    }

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

    #[test]
    fn server_identity_defaults_when_unset_and_is_kept_when_given() {
        let info = |extra: Value| {
            let mut payload = json!({"request": {"jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":"2024-11-05","capabilities":{},
                          "clientInfo":{"name":"t","version":"1"}}}});
            for (key, value) in extra.as_object().unwrap() {
                payload[key] = value.clone();
            }
            let raw = crate::ffi::ish_invoke_json("mcp.server.dispatch", &payload.to_string());
            let out = serde_json::from_str::<Value>(&raw).unwrap();
            assert_eq!(out["ok"], true, "{out}");
            out["data"]["response"]["result"]["serverInfo"].clone()
        };
        let absent = info(json!({}));
        assert_eq!(absent["name"], "ish-mcp-server", "{absent}");
        assert!(!absent["version"].as_str().unwrap().is_empty());
        let null = info(json!({"server_name": null, "server_version": null}));
        assert_eq!(null["name"], "ish-mcp-server", "{null}");
        // An empty identity reaches ish-caps unchanged, which has always answered it with the default.
        let empty = info(json!({"server_name": "", "server_version": ""}));
        assert_eq!(empty["name"], "ish-mcp-server", "{empty}");
        assert!(!empty["version"].as_str().unwrap().is_empty(), "{empty}");
        let named = info(json!({"server_name": "custom", "server_version": "9"}));
        assert_eq!(named["name"], "custom");
        assert_eq!(named["version"], "9");
    }

    #[test]
    fn only_an_absent_or_null_identity_field_selects_the_default() {
        let args = json!({"a": "", "b": null, "c": "x"});
        assert_eq!(super::server_text(&args, "a", "dflt"), "");
        assert_eq!(super::server_text(&args, "b", "dflt"), "dflt");
        assert_eq!(super::server_text(&args, "missing", "dflt"), "dflt");
        assert_eq!(super::server_text(&args, "c", "dflt"), "x");
    }

    #[test]
    fn complete_tool_and_complete_result_take_the_identity_as_given() {
        // Modern responses carry the server identity in `_meta`. ish-caps answers an empty identity with its
        // default (as it always has); the ffi layer itself no longer rewrites an empty string.
        let meta = |op: &str, extra: Value| {
            let mut payload = match op {
                "mcp.server.complete_tool" => {
                    json!({"id": 7, "modern": true, "tool_result": {"content": []}})
                }
                _ => json!({"id": 7, "modern": true, "result": {"ok": true}}),
            };
            for (key, value) in extra.as_object().unwrap() {
                payload[key] = value.clone();
            }
            let raw = crate::ffi::ish_invoke_json(op, &payload.to_string());
            let out = serde_json::from_str::<Value>(&raw).unwrap();
            assert_eq!(out["ok"], true, "{op}: {out}");
            out["data"]["result"]["_meta"]["io.modelcontextprotocol/serverInfo"].clone()
        };
        for op in ["mcp.server.complete_tool", "mcp.server.complete_result"] {
            let named = meta(op, json!({"server_name": "custom", "server_version": "9"}));
            assert_eq!(named, json!({"name": "custom", "version": "9"}), "{op}");
            for unset in [
                json!({}),
                json!({"server_name": null, "server_version": null}),
            ] {
                let info = meta(op, unset);
                assert_eq!(info["name"], "ish-mcp-server", "{op}: {info}");
                assert_eq!(info["version"], env!("CARGO_PKG_VERSION"), "{op}: {info}");
            }
            let empty = meta(op, json!({"server_name": "", "server_version": ""}));
            assert_eq!(empty["name"], "ish-mcp-server", "{op}: {empty}");
        }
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
        let closed = invoke("handle.close", json!({"handle":handle}));
        assert_eq!(closed["data"]["closed"], true);
        server.join().unwrap();
    }

    /// An MCP tool's `isError` result fails `call_tool` (so an agent sees a failed tool call) and
    /// image content comes back as image parts, through both the typed operation and the
    /// `mcp.transport.call` action the agent-tool descriptors use.
    #[test]
    fn a_tool_error_fails_the_call_and_images_come_back_as_parts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let body = loop {
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0, "client closed before the request arrived");
                    bytes.extend_from_slice(&chunk[..count]);
                    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_string();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break bytes[end + 4..end + 4 + length].to_vec();
                    }
                };
                let request: Value = serde_json::from_slice(&body).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "server/discover" => {
                        json!({"supportedVersions":[crate::mcp::MCP_MODERN_VERSION]})
                    }
                    "tools/call" if request["params"]["name"] == "broken" => json!({
                        "content": [{"type": "text", "text": "the probe broke"}],
                        "isError": true,
                    }),
                    "tools/call" => json!({"content": [
                        {"type": "text", "text": "a picture"},
                        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="},
                    ]}),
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

        let failed = invoke(
            "mcp.transport.call_tool",
            json!({"handle":handle,"name":"broken","arguments":{}}),
        );
        assert_eq!(failed["ok"], false, "{failed}");
        assert_eq!(failed["error"], "the probe broke", "{failed}");
        let failed = invoke(
            "mcp.transport.call",
            json!({"handle":handle,"action":"call_tool","params":{"name":"broken"}}),
        );
        assert_eq!(failed["ok"], false, "{failed}");

        let expected_parts = json!([
            {"type": "text", "text": "a picture"},
            {"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo="},
        ]);
        for (operation, payload) in [
            (
                "mcp.transport.call_tool",
                json!({"handle":handle,"name":"picture","arguments":{}}),
            ),
            (
                "mcp.transport.call",
                json!({"handle":handle,"action":"call_tool","params":{"name":"picture"}}),
            ),
        ] {
            let pictured = invoke(operation, payload);
            assert_eq!(pictured["ok"], true, "{pictured}");
            assert_eq!(pictured["data"]["parts"], expected_parts, "{pictured}");
            assert_eq!(
                pictured["data"]["text"], "a picture\n[image: image/png]",
                "{pictured}"
            );
        }
        let closed = invoke("handle.close", json!({"handle":handle}));
        assert_eq!(closed["data"]["closed"], true);
        server.join().unwrap();
    }

    /// One JSON-RPC request read from an HTTP connection (headers, then `Content-Length` bytes).
    fn read_json_request(stream: &mut std::net::TcpStream) -> Value {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0, "client closed before the request arrived");
            bytes.extend_from_slice(&chunk[..count]);
            let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..end]).to_string();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                return serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap();
            }
        }
    }

    fn write_json_reply(stream: &mut std::net::TcpStream, request: &Value, result: Value) {
        let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            response.len(),
            response
        )
        .unwrap();
    }

    mod agent_run {
        //! An agent run through the core's run path, with a scripted model, that gets an MCP
        //! server from the agent definition's `mcp_servers` (as every SDK passes it).
        use super::super::super::{global_registry, run_agent, HostRunExtras};
        use super::{read_json_request, write_json_reply};
        use parking_lot::Mutex;
        use serde_json::{json, Value};
        use std::collections::VecDeque;
        use std::ffi::{c_char, c_void, CStr, CString};
        use std::net::TcpListener;
        use std::thread;

        /// A 1x1 PNG, base64: the run decodes images before it hands them to the model.
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

        struct Model {
            script: Mutex<VecDeque<Value>>,
            requests: Mutex<Vec<Value>>,
        }

        unsafe extern "C" fn model_callback(
            request: *const c_char,
            result: *mut *const c_char,
            user_data: *mut c_void,
        ) -> i32 {
            let model = &*(user_data as *const Model);
            let request: Value =
                serde_json::from_str(&CStr::from_ptr(request).to_string_lossy()).unwrap();
            model.requests.lock().push(request);
            let response = model
                .script
                .lock()
                .pop_front()
                .unwrap_or_else(|| json!({"content": "script exhausted"}));
            *result = CString::new(response.to_string()).unwrap().into_raw();
            0
        }

        unsafe extern "C" fn release_text(result: *const c_char, _user_data: *mut c_void) {
            drop(CString::from_raw(result as *mut c_char));
        }

        #[test]
        fn an_mcp_image_reaches_the_model_as_an_image_part() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let request = read_json_request(&mut stream);
                    let method = request["method"].as_str().unwrap().to_owned();
                    let result = match method.as_str() {
                        "server/discover" => {
                            json!({"supportedVersions":[crate::mcp::MCP_MODERN_VERSION]})
                        }
                        "tools/list" => json!({"tools":[{
                            "name": "snap",
                            "description": "Take a picture",
                            "inputSchema": {"type": "object"},
                        }]}),
                        "tools/call" => json!({"content": [
                            {"type": "text", "text": "a picture"},
                            {"type": "image", "mimeType": "image/png", "data": PNG},
                        ]}),
                        other => panic!("unexpected test MCP method {other}"),
                    };
                    write_json_reply(&mut stream, &request, result);
                    if method == "tools/call" {
                        break;
                    }
                }
            });
            let model = Model {
                script: Mutex::new(VecDeque::from([
                    json!({"tool_calls": [{"id": "call_1", "name": "snap", "arguments": {}}]}),
                    json!({"content": "done"}),
                ])),
                requests: Mutex::new(Vec::new()),
            };
            let user_data = &model as *const Model as usize;
            let result = run_agent(
                &json!({
                    "user_prompt": "take a picture",
                    // The handler's model reads images only when its configuration says so.
                    "model_config": {"images": true},
                    "mcp_servers": [format!("http://{address}/mcp")],
                }),
                global_registry(),
                None,
                None,
                None,
                None,
                None,
                Some((model_callback, release_text, user_data)),
                HostRunExtras::default(),
            )
            .unwrap();
            assert_eq!(result["content"], "done", "{result}");
            server.join().unwrap();
            let requests = model.requests.lock();
            let tool_message = requests
                .last()
                .and_then(|request| request["messages"].as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .find(|message| message["role"] == "tool")
                .expect("the model saw the tool result");
            let parts = tool_message["content"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                parts.iter().any(|part| part["type"] == "image"
                    && part["media_type"] == "image/png"
                    && part["data"] == PNG),
                "{tool_message}"
            );
            assert!(
                parts
                    .iter()
                    .all(|part| part["text"] != "a picture\n[image: image/png]"),
                "{tool_message}"
            );
        }
    }

    fn server_op(reg: &UniversalHandleRegistry, op: &str, args: Value) -> Result<Value, String> {
        dispatch(op, &args, reg).expect("an mcp.server operation")
    }

    fn new_server(reg: &UniversalHandleRegistry, args: Value) -> String {
        server_op(reg, "mcp.server.create", args).unwrap()["handle"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn register(
        reg: &UniversalHandleRegistry,
        handle: &str,
        kind: &str,
        descriptor: Value,
    ) -> Result<Value, String> {
        server_op(
            reg,
            "mcp.server.register",
            json!({"handle": handle, "kind": kind, "descriptor": descriptor, "has_handler": true}),
        )
    }

    #[test]
    fn a_registered_tool_lists_an_input_schema_built_from_its_parameters_and_only_mcp_members() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(&reg, json!({"server_name": "srv"}));
        for descriptor in [
            json!({"name": "short", "description": "d", "parameters": "city: string, days: integer?", "function": "x"}),
            json!({"name": "full", "parameters": "", "schema": {"type": "object", "properties": {"q": {"type": "string"}}}}),
            json!({"name": "snake", "input_schema": {"type": "object", "properties": {"r": {"type": "integer"}}}}),
            json!({"name": "own", "inputSchema": {"type": "object", "properties": {"s": {"type": "string"}}}, "parameters": "ignored: string"}),
            json!({"name": "empty", "inputSchema": {}, "parameters": "n: integer", "annotations": {"readOnlyHint": true}}),
            json!({"name": "bare"}),
        ] {
            register(&reg, &handle, "tool", descriptor).unwrap();
        }
        let catalog =
            server_call_request("mcp.server.handle", &json!({"handle": handle}), &reg).unwrap();
        let listed = server_op(
            &reg,
            "mcp.server.dispatch",
            json!({"request": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, "tools": catalog["tools"]}),
        )
        .unwrap();
        let tools = listed["response"]["result"]["tools"].clone();
        let short = json!({"type": "object", "properties": {"city": {"type": "string"}, "days": {"type": "integer"}}, "required": ["city"]});
        assert_eq!(
            tools,
            json!([
                {"name": "short", "description": "d", "inputSchema": short},
                {"name": "full", "description": "Tool full", "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}},
                {"name": "snake", "description": "Tool snake", "inputSchema": {"type": "object", "properties": {"r": {"type": "integer"}}}},
                {"name": "own", "description": "Tool own", "inputSchema": {"type": "object", "properties": {"s": {"type": "string"}}}},
                {"name": "empty", "description": "Tool empty", "annotations": {"readOnlyHint": true},
                 "inputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]}},
                {"name": "bare", "description": "Tool bare", "inputSchema": {"type": "object", "properties": {}}}
            ])
        );
        let refused = register(
            &reg,
            &handle,
            "tool",
            json!({"name": "bad", "parameters": "city: text"}),
        );
        assert!(
            refused.unwrap_err().contains("bad"),
            "an unknown type in the short form is refused by name"
        );
    }

    #[test]
    fn a_server_keeps_its_catalog_and_the_first_descriptor_of_a_key_wins() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(&reg, json!({"server_name": "srv", "instructions": "hi"}));
        let first = register(
            &reg,
            &handle,
            "tool",
            json!({"name": "echo", "description": "1"}),
        );
        assert_eq!(
            first.unwrap(),
            json!({"handler": "tool:echo", "added": true})
        );
        let again = register(
            &reg,
            &handle,
            "tool",
            json!({"name": "echo", "description": "2"}),
        );
        assert_eq!(
            again.unwrap(),
            json!({"handler": "tool:echo", "added": false})
        );
        // Each kind is keyed by its own member and handler prefix.
        for (kind, descriptor, handler) in [
            (
                "resource",
                json!({"uri": "file:///a"}),
                "resource:file:///a",
            ),
            (
                "template",
                json!({"uriTemplate": "file:///{id}"}),
                "template:file:///{id}",
            ),
            ("prompt", json!({"name": "greet"}), "prompt:greet"),
            ("prompt", json!({"name": "echo"}), "prompt:echo"),
        ] {
            let out = register(&reg, &handle, kind, descriptor).unwrap();
            assert_eq!(out, json!({"handler": handler, "added": true}));
        }
        let request =
            server_call_request("mcp.server.handle", &json!({"handle": handle}), &reg).unwrap();
        assert_eq!(
            request["tools"],
            json!([{"name": "echo", "description": "1"}])
        );
        assert_eq!(request["resources"], json!([{"uri": "file:///a"}]));
        assert_eq!(
            request["resource_templates"],
            json!([{"uriTemplate": "file:///{id}"}])
        );
        assert_eq!(
            request["prompts"],
            json!([{"name": "greet"}, {"name": "echo"}])
        );
        assert_eq!(request["server_name"], "srv");
        assert_eq!(request["instructions"], "hi");
        assert!(request.get("server_version").is_none());
        assert!(request.get("catalog_page_size").is_none());
    }

    #[test]
    fn a_call_reads_the_catalog_of_its_handle_and_keeps_its_own_members() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(&reg, json!({}));
        register(&reg, &handle, "tool", json!({"name": "t"})).unwrap();
        let args = json!({
            "handle": handle,
            "request": {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            "registered_handlers": ["tool:t"],
            "max_line_bytes": 9,
            "tools": [{"name": "inline"}],
            "server_name": "inline",
        });
        let request = server_call_request("mcp.server.serve_stdio", &args, &reg).unwrap();
        assert_eq!(request["tools"], json!([{"name": "t"}]));
        assert_eq!(request["registered_handlers"], json!(["tool:t"]));
        assert_eq!(request["max_line_bytes"], 9);
        assert_eq!(request["request"]["method"], "ping");
        assert!(request.get("server_name").is_none());
    }

    #[test]
    fn configure_sets_clears_and_refuses_without_changing_anything() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(
            &reg,
            json!({"server_name": "n", "server_version": "v", "instructions": "i", "catalog_page_size": 5}),
        );
        let read = |reg: &UniversalHandleRegistry| {
            server_call_request("mcp.server.handle", &json!({"handle": handle}), reg).unwrap()
        };
        let before = read(&reg);
        assert_eq!(before["catalog_page_size"], 5);
        // Absent members stay; null or empty text and a null page size clear.
        let set = |args: Value| {
            let mut args = args;
            args["handle"] = json!(handle);
            server_op(&reg, "mcp.server.configure", args)
        };
        assert_eq!(set(json!({"instructions": "j"})).unwrap(), json!({}));
        assert_eq!(read(&reg)["instructions"], "j");
        assert_eq!(read(&reg)["server_name"], "n");
        set(json!({"server_name": "", "server_version": null, "catalog_page_size": null})).unwrap();
        let after = read(&reg);
        for member in ["server_name", "server_version", "catalog_page_size"] {
            assert!(after.get(member).is_none(), "{member}: {after}");
        }
        // A refused call changes nothing, even for the members before the bad one.
        for bad in [
            json!({"instructions": "k", "server_name": 3}),
            json!({"instructions": "k", "server_version": []}),
            json!({"instructions": "k", "instructions_": 1, "catalog_page_size": 0}),
            json!({"instructions": "k", "catalog_page_size": "9"}),
            json!({"instructions": "k", "catalog_page_size": 1.5}),
        ] {
            let error = set(bad).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{error}"
            );
        }
        assert_eq!(read(&reg)["instructions"], "j");
    }

    #[test]
    fn create_refuses_bad_identity_members() {
        let reg = UniversalHandleRegistry::default();
        for bad in [
            json!({"server_name": 1}),
            json!({"server_version": {}}),
            json!({"instructions": false}),
            json!({"catalog_page_size": 0}),
            json!({"catalog_page_size": -2}),
        ] {
            let error = server_op(&reg, "mcp.server.create", bad.clone()).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{bad}: {error}"
            );
        }
        assert!(reg.mcp_servers.is_empty());
    }

    #[test]
    fn a_tool_with_a_gate_is_not_registered_and_the_member_is_named() {
        let reg = UniversalHandleRegistry::default();
        let handle = server_op(&reg, "mcp.server.create", json!({})).unwrap()["handle"].clone();
        let register = |descriptor: Value| {
            let args = json!({"handle": handle, "kind": "tool", "descriptor": descriptor, "has_handler": true});
            server_op(&reg, "mcp.server.register", args)
        };
        for (key, value, member) in [
            ("requires_approval", json!(true), "requires_approval"),
            ("requires_skill", json!("ops"), "requires_skill"),
            ("skill_catalog_handle", json!("skills_1"), "skills"),
        ] {
            let mut descriptor = json!({"name": "wipe"});
            descriptor[key] = value;
            let error = register(descriptor).unwrap_err();
            assert!(
                error.starts_with(super::super::INVALID_ARGUMENT_PREFIX),
                "{error}"
            );
            let named = format!("tool 'wipe' sets {member}, which an McpServer cannot apply");
            assert!(error.contains(&named), "{error}");
        }
        let error = register(json!({"name": "wipe", "exposed_to_model": false})).unwrap_err();
        assert!(
            error.contains("tool 'wipe' sets exposed_to_model to false")
                && error.contains("A tool that an MCP client must not see is not registered"),
            "{error}"
        );
        // Nothing was kept, and a member that sets no gate is served.
        let open = json!({"name": "wipe", "requires_approval": false, "requires_skill": null, "exposed_to_model": true, "max_result_chars": 10});
        assert_eq!(register(open).unwrap()["added"], json!(true));
    }

    #[test]
    fn register_refuses_every_malformed_entry_and_unknown_servers() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(&reg, json!({}));
        let refused = |args: Value, needle: &str| {
            let error = server_op(&reg, "mcp.server.register", args).unwrap_err();
            assert!(
                error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX),
                "{error}"
            );
            assert!(error.contains(needle), "{error}");
        };
        refused(
            json!({"handle": handle, "kind": "other", "descriptor": {}, "has_handler": true}),
            "kind must be tool, resource, template, or prompt",
        );
        refused(
            json!({"handle": handle, "kind": "tool", "descriptor": {"description": "x"}, "has_handler": true}),
            "tool needs a string name and a handler",
        );
        refused(
            json!({"handle": handle, "kind": "resource", "descriptor": {"uri": 3}, "has_handler": true}),
            "resource needs a string uri and a handler",
        );
        refused(
            json!({"handle": handle, "kind": "template", "descriptor": "uriTemplate", "has_handler": true}),
            "template needs a string uriTemplate and a handler",
        );
        refused(
            json!({"handle": handle, "kind": "prompt", "descriptor": {"name": "p"}, "has_handler": false}),
            "prompt needs a string name and a handler",
        );
        refused(
            json!({"handle": handle, "kind": "prompt", "descriptor": {"name": "p"}}),
            "prompt needs a string name and a handler",
        );
        refused(
            json!({"kind": "tool", "descriptor": {"name": "t"}, "has_handler": true}),
            "needs a string handle",
        );
        refused(
            json!({"handle": "mcp_server_missing", "kind": "tool", "descriptor": {"name": "t"}, "has_handler": true}),
            "Invalid MCP server handle",
        );
        let configure = server_op(
            &reg,
            "mcp.server.configure",
            json!({"handle": "mcp_server_missing"}),
        )
        .unwrap_err();
        assert!(
            configure.contains("Invalid MCP server handle"),
            "{configure}"
        );
        let configure = server_op(&reg, "mcp.server.configure", json!({})).unwrap_err();
        assert!(configure.contains("needs a string handle"), "{configure}");
        // Nothing was stored by a refused call.
        let request =
            server_call_request("mcp.server.handle", &json!({"handle": handle}), &reg).unwrap();
        assert_eq!(request["tools"], json!([]));
        assert_eq!(request["prompts"], json!([]));
    }

    #[test]
    fn the_server_handle_closes_through_handle_close() {
        let reg = UniversalHandleRegistry::default();
        let handle = new_server(&reg, json!({}));
        assert!(crate::ffi::handles::close_registered_handle(&reg, &handle).unwrap());
        let error =
            server_call_request("mcp.server.handle", &json!({"handle": handle}), &reg).unwrap_err();
        assert!(error.contains("Invalid MCP server handle"), "{error}");
        assert!(!crate::ffi::handles::close_registered_handle(&reg, &handle).unwrap());
    }
}

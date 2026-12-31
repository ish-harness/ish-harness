//! Language-neutral MCP JSON-RPC framing and server protocol behavior.
//!
//! Transport I/O and invocation of host-language tools stay in each SDK. This
//! module owns request construction, protocol version handling, tool catalog
//! normalization, dispatch decisions, and response envelopes.

use base64::Engine as _;
use serde_json::{json, Map, Value};

mod http;
pub(crate) mod model_output;
mod param_headers;
pub use http::{with_address_guard, AddressGuard};
pub(crate) mod process;
pub mod transports;

pub use model_output::{
    mcp_output_reader_schema, McpOutputStore, ModelToolOutput, MCP_OUTPUT_READER,
    MCP_OUTPUT_READER_DESCRIPTION, MCP_STORED_OUTPUT_LIMIT_BYTES,
};

pub const MCP_MODERN_VERSION: &str = "2026-07-28";
pub const MCP_LEGACY_VERSION: &str = "2025-11-25";
pub const MCP_OLDEST_VERSION: &str = "2024-11-05";
pub const MCP_MAX_CATALOG_PAGES: usize = 64;
/// Fixed server-side page size for the static list catalogs.
pub const MCP_CATALOG_PAGE_SIZE: usize = 100;
pub const SERVER_INFO_META_KEY: &str = "io.modelcontextprotocol/serverInfo";
const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_INFO_META_KEY: &str = "io.modelcontextprotocol/clientInfo";
const CLIENT_CAPABILITIES_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

fn rpc_result(id: Value, mut result: Value, modern: bool, name: &str, version: &str) -> Value {
    let name = if name.is_empty() {
        "ish-mcp-server"
    } else {
        name
    };
    let version = if version.is_empty() {
        env!("CARGO_PKG_VERSION")
    } else {
        version
    };
    if modern {
        if let Some(object) = result.as_object_mut() {
            object.insert("resultType".into(), Value::String("complete".into()));
            object.insert(
                "_meta".into(),
                json!({SERVER_INFO_META_KEY: {"name": name, "version": version}}),
            );
        }
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }
}

fn rpc_error(id: Option<Value>, code: i64, message: &str) -> Value {
    let mut response = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    if let Some(id) = id {
        response["id"] = id;
    }
    response
}

/// Build a JSON-RPC error response for a host-side resource or prompt failure.
pub fn server_error(id: Value, code: i64, message: &str) -> Value {
    rpc_error(Some(id), code, message)
}

fn is_modern(request: &Value) -> bool {
    request
        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
        .and_then(Value::as_str)
        == Some(MCP_MODERN_VERSION)
}

fn request_protocol_version(request: &Value) -> Option<&str> {
    request
        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
        .and_then(Value::as_str)
}

fn server_info(name: &str, version: &str) -> Value {
    json!({
        "name": if name.is_empty() { "ish-mcp-server" } else { name },
        "version": if version.is_empty() { env!("CARGO_PKG_VERSION") } else { version },
    })
}

fn encode_catalog_cursor(kind: &str, offset: usize) -> String {
    let payload = format!("{kind}:{offset}");
    let encoded: String = payload.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("ish1.{encoded}")
}

fn catalog_page(
    params: &Value,
    kind: &str,
    items: Vec<Value>,
    page_size: usize,
) -> Result<(Vec<Value>, Option<String>), &'static str> {
    let offset = match params.get("cursor") {
        None => 0,
        Some(Value::String(cursor)) => {
            let encoded = cursor
                .strip_prefix("ish1.")
                .ok_or("Invalid pagination cursor")?;
            if encoded.is_empty() || encoded.len() % 2 != 0 {
                return Err("Invalid pagination cursor");
            }
            let bytes = encoded
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let pair =
                        std::str::from_utf8(pair).map_err(|_| "Invalid pagination cursor")?;
                    u8::from_str_radix(pair, 16).map_err(|_| "Invalid pagination cursor")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let payload = String::from_utf8(bytes).map_err(|_| "Invalid pagination cursor")?;
            let (cursor_kind, raw_offset) =
                payload.split_once(':').ok_or("Invalid pagination cursor")?;
            if cursor_kind != kind {
                return Err("Invalid pagination cursor");
            }
            let offset = raw_offset
                .parse::<usize>()
                .map_err(|_| "Invalid pagination cursor")?;
            if offset == 0 || offset >= items.len() {
                return Err("Invalid pagination cursor");
            }
            offset
        }
        Some(_) => return Err("Pagination cursor must be a string"),
    };

    let end = offset.saturating_add(page_size).min(items.len());
    let next_cursor = (end < items.len()).then(|| encode_catalog_cursor(kind, end));
    Ok((
        items.into_iter().skip(offset).take(end - offset).collect(),
        next_cursor,
    ))
}

/// Match the supported URI resource-template subset: literal URI text and
/// individual `{variable}` expressions. Operators, modifiers, and compound
/// expressions are rejected so adapters share predictable captures.
///
/// Where the URI can be split in more than one way, each variable in turn takes
/// as little as lets the rest match.
fn match_resource_template(
    template: &str,
    uri: &str,
) -> Result<Option<Map<String, Value>>, &'static str> {
    let Some(open) = template.find('{') else {
        if template.contains('}') {
            return Err("Malformed resource URI template");
        }
        return Ok((uri == template).then(Map::new));
    };
    let Some(uri) = uri.strip_prefix(&template[..open]) else {
        return Ok(None);
    };
    let parts = template_parts(&template[open..])?;

    // For each variable, last first: the places in the URI from which it and all after it match.
    let bytes = uri.as_bytes();
    let units: Vec<Option<usize>> = (0..bytes.len())
        .map(|at| capture_unit(&bytes[at..]))
        .collect();
    let mut starts: Vec<Vec<bool>> = vec![Vec::new(); parts.len()];
    // Whether the variable `index` may end at `end`.
    let ends = |starts: &[Vec<bool>], index: usize, end: usize| {
        let literal = parts[index].1.as_bytes();
        bytes[end..].starts_with(literal)
            && match starts.get(index + 1) {
                Some(next) => next[end + literal.len()],
                None => end + literal.len() == bytes.len(),
            }
    };
    for index in (0..parts.len()).rev() {
        let mut from = vec![false; bytes.len() + 1];
        for at in (0..bytes.len()).rev() {
            if let Some(end) = units[at].map(|unit| at + unit) {
                from[at] = ends(&starts, index, end) || from[end];
            }
        }
        starts[index] = from;
    }
    if !starts[0][0] {
        return Ok(None);
    }

    let mut arguments = Map::new();
    let mut at = 0;
    for (index, (variable, literal)) in parts.iter().enumerate() {
        let mut end = at;
        // The variable matches from `at`, so one of the ends its units lead to is good.
        while let Some(unit) = units.get(end).copied().flatten() {
            end += unit;
            if ends(&starts, index, end) {
                break;
            }
        }
        let Some(value) = percent_decode_utf8(&uri[at..end]) else {
            return Ok(None);
        };
        arguments.insert((*variable).to_owned(), Value::String(value));
        at = end + literal.len();
    }
    Ok(Some(arguments))
}

/// The variables of a template that begins with `{`, each with the literal text after it.
fn template_parts(mut template: &str) -> Result<Vec<(&str, &str)>, &'static str> {
    let mut parts: Vec<(&str, &str)> = Vec::new();
    while let Some(expression) = template.strip_prefix('{') {
        let Some(close) = expression.find('}') else {
            return Err("Malformed resource URI template");
        };
        let variable = &expression[..close];
        if variable.is_empty()
            || !variable
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err("Unsupported resource URI template expression");
        }
        if parts.iter().any(|(other, _)| *other == variable) {
            return Err("Repeated resource URI template variables are unsupported");
        }
        let rest = &expression[close + 1..];
        let (literal, next) = rest.split_at(rest.find('{').unwrap_or(rest.len()));
        // Adjacent expressions have no delimiter from which to recover the
        // individual variable values. Reject them instead of assigning the
        // entire remaining URI to the first variable.
        if literal.is_empty() && !next.is_empty() {
            return Err("Adjacent resource URI template variables are unsupported");
        }
        if next.is_empty() && literal.contains('}') {
            return Err("Malformed resource URI template");
        }
        parts.push((variable, literal));
        template = next;
    }
    Ok(parts)
}

/// How long the next character of a captured value is at the start of `uri`; `None` when none can begin there.
/// This subset permits slash-separated path captures, but query and fragment
/// delimiters are URI structure and must be percent encoded to belong to a
/// captured value. Percent escapes must be whole and spell UTF-8.
fn capture_unit(uri: &[u8]) -> Option<usize> {
    let escaped = |at: usize| {
        let pair = uri.get(at..at + 3).filter(|pair| pair[0] == b'%')?;
        let hex = |digit: u8| char::from(digit).to_digit(16);
        u8::try_from(hex(pair[1])? * 16 + hex(pair[2])?).ok()
    };
    let &first = uri.first()?;
    if first != b'%' {
        let plain =
            first.is_ascii_alphanumeric() || matches!(first, b'-' | b'.' | b'_' | b'~' | b'/');
        return plain.then_some(1);
    }
    let mut character = vec![escaped(0)?];
    let length = match character[0] {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    for index in 1..length {
        character.push(escaped(3 * index)?);
    }
    std::str::from_utf8(&character)
        .is_ok()
        .then_some(3 * length)
}

fn percent_decode_utf8(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let pair = bytes.get(index + 1..index + 3)?;
            let hex = std::str::from_utf8(pair).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Build one MCP client request using either the stateless modern envelope or
/// the legacy initialize protocol.
pub fn client_request(
    id: Value,
    method: &str,
    mut params: Value,
    protocol_version: &str,
    client_name: &str,
    client_version: &str,
) -> Value {
    if !params.is_object() {
        params = Value::Object(Map::new());
    }
    let params_object = params.as_object_mut().expect("params normalized to object");
    if method == "initialize" {
        params_object.insert(
            "protocolVersion".into(),
            Value::String(protocol_version.to_string()),
        );
        params_object
            .entry("capabilities")
            .or_insert_with(|| json!({}));
        params_object
            .entry("clientInfo")
            .or_insert_with(|| json!({"name": client_name, "version": client_version}));
    } else if protocol_version == MCP_MODERN_VERSION {
        let meta = params_object
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if !meta.is_object() {
            *meta = Value::Object(Map::new());
        }
        let meta = meta.as_object_mut().expect("meta normalized to object");
        meta.insert(
            PROTOCOL_VERSION_META_KEY.into(),
            Value::String(protocol_version.to_string()),
        );
        meta.insert(
            CLIENT_INFO_META_KEY.into(),
            json!({"name": client_name, "version": client_version}),
        );
        meta.insert(CLIENT_CAPABILITIES_META_KEY.into(), json!({}));
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// Build one MCP notification. Notifications do not carry JSON-RPC ids.
pub fn client_notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// Extract a successful JSON-RPC result or return the peer's error message.
pub fn client_result(response: &Value) -> Result<Value, String> {
    client_result_for_id(response, None)
}

/// Extract a JSON-RPC result while verifying response/request correlation when
/// the caller knows the request id (notably HTTP transports with concurrency).
pub fn client_result_for_id(
    response: &Value,
    expected_id: Option<&Value>,
) -> Result<Value, String> {
    if response.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("MCP response must use JSON-RPC 2.0".to_string());
    }
    let response_id = response
        .get("id")
        .ok_or_else(|| "MCP response is missing its id".to_string())?;
    if !response_id.is_null() && !response_id.is_string() && !response_id.is_number() {
        return Err("MCP response id must be a string, number, or null".to_string());
    }
    if let Some(expected_id) = expected_id {
        if response_id != expected_id {
            return Err("MCP response id does not match the request id".to_string());
        }
    }
    match (response.get("result"), response.get("error")) {
        (Some(_), Some(_)) => Err("MCP response cannot contain both result and error".to_string()),
        (None, None) => Err("MCP response has neither result nor error".to_string()),
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) => {
            if error.get("code").and_then(Value::as_i64).is_none()
                || error.get("message").and_then(Value::as_str).is_none()
            {
                return Err(
                    "MCP JSON-RPC error must contain an integer code and string message"
                        .to_string(),
                );
            }
            Err(error["message"]
                .as_str()
                .unwrap_or("MCP JSON-RPC error")
                .to_string())
        }
    }
}

/// Parse a complete transport response and return its JSON-RPC id plus either
/// its result value or the server's error message.
pub fn client_route_response(
    response_json: &str,
) -> Result<(Value, Result<Value, String>), String> {
    let response: Value = serde_json::from_str(response_json)
        .map_err(|error| format!("invalid MCP response JSON: {error}"))?;
    let id = response.get("id").cloned().unwrap_or(Value::Null);
    let result = client_result(&response);
    Ok((id, result))
}

/// Normalize a tools/list result into tool definitions.
pub fn client_tools(result: &Value) -> Result<Vec<Value>, String> {
    client_catalog(result, "tools")
}

/// Normalize one list response for a language-neutral MCP catalog operation.
pub fn client_catalog(result: &Value, kind: &str) -> Result<Vec<Value>, String> {
    let field = match kind {
        "tools" => "tools",
        "resources" => "resources",
        "prompts" => "prompts",
        _ => return Err(format!("unsupported MCP catalog '{kind}'")),
    };
    result
        .get(field)
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| format!("MCP {field}/list result is missing its {field} array"))
}

/// Normalize one MCP paginated catalog response. Cursor values are opaque to
/// clients; only Rust validates that the optional field has the expected JSON
/// string shape. The host transport remains responsible for fetching pages.
pub fn client_catalog_page(
    result: &Value,
    kind: &str,
) -> Result<(Vec<Value>, Option<String>), String> {
    let items = client_catalog(result, kind)?;
    let next_cursor = match result.get("nextCursor") {
        None => None,
        Some(Value::String(cursor)) => Some(cursor.clone()),
        Some(_) => return Err("MCP nextCursor must be a string".to_string()),
    };
    Ok((items, next_cursor))
}

/// Validate the continuation state for a paginated client catalog request.
pub fn client_catalog_continue(
    next_cursor: Option<&str>,
    seen_cursors: &[String],
    pages_returned: usize,
) -> Result<bool, String> {
    client_catalog_continue_bounded(
        next_cursor,
        seen_cursors,
        pages_returned,
        MCP_MAX_CATALOG_PAGES,
    )
}

/// The error text of a catalog whose pagination reached its page limit (`MCP catalog exceeded the <n>-page
/// limit`); ish-core reports it with the stable code `catalog_page_limit`.
pub const CATALOG_PAGE_LIMIT_ERROR_PREFIX: &str = "MCP catalog exceeded the ";

/// The error text of a catalog that repeated a pagination cursor; ish-core reports it with the stable code
/// `catalog_cursor_repeated`.
pub const CATALOG_REPEATED_CURSOR_ERROR: &str = "MCP catalog returned a repeated pagination cursor";

/// [`client_catalog_continue`] with a page limit of `max_pages` instead of the default.
pub fn client_catalog_continue_bounded(
    next_cursor: Option<&str>,
    seen_cursors: &[String],
    pages_returned: usize,
    max_pages: usize,
) -> Result<bool, String> {
    let Some(cursor) = next_cursor else {
        return Ok(false);
    };
    if seen_cursors.iter().any(|seen| seen == cursor) {
        return Err(CATALOG_REPEATED_CURSOR_ERROR.to_string());
    }
    if pages_returned >= max_pages {
        return Err(format!(
            "{CATALOG_PAGE_LIMIT_ERROR_PREFIX}{max_pages}-page limit"
        ));
    }
    Ok(true)
}

/// A tools/call result as ish tool output.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientToolOutput {
    /// The server flagged the result as a tool error (`isError`); the model should see it as a
    /// failed tool call.
    pub is_error: bool,
    /// The content in order: text, images the models accept, and a short note for every other
    /// kind of content, so nothing is dropped without a trace.
    pub parts: Vec<ish_data_plane::types::MessagePart>,
}

impl ClientToolOutput {
    /// The text form: see [`tool_parts_text`].
    pub fn text(&self) -> String {
        tool_parts_text(&self.parts)
    }
}

/// The text form of MCP tool output parts: text parts joined by newlines, a note for each image.
pub fn tool_parts_text(parts: &[ish_data_plane::types::MessagePart]) -> String {
    use ish_data_plane::types::MessagePart;
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.clone()),
            MessagePart::Image { media_type, .. } => Some(format!("[image: {media_type}]")),
            MessagePart::Reasoning { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Image types a model accepts as an image part, as the `read` tool returns them.
const TOOL_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

fn tool_content_part(content: &Value) -> ish_data_plane::types::MessagePart {
    use ish_data_plane::types::MessagePart;
    let field = |name: &str| content.get(name).and_then(Value::as_str);
    let kind = field("type").unwrap_or("");
    match kind {
        "text" => MessagePart::text(field("text").unwrap_or("")),
        "image" => {
            let media_type = field("mimeType").unwrap_or("");
            match field("data") {
                Some(data) if TOOL_IMAGE_TYPES.contains(&media_type) && !data.is_empty() => {
                    MessagePart::image(media_type, data)
                }
                _ => MessagePart::text(format!(
                    "[the MCP tool returned an image ({media_type}) that cannot be shown]"
                )),
            }
        }
        "resource" => {
            let resource = content.get("resource").cloned().unwrap_or(Value::Null);
            let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
            match resource.get("text").and_then(Value::as_str) {
                Some(text) => MessagePart::text(format!("[resource {uri}]\n{text}")),
                None => {
                    let media_type = resource
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("binary");
                    MessagePart::text(format!(
                        "[the MCP tool returned a {media_type} resource {uri} that cannot be shown]"
                    ))
                }
            }
        }
        "resource_link" => MessagePart::text(format!(
            "[resource link: {} {}]",
            field("name").unwrap_or(""),
            field("uri").unwrap_or("")
        )),
        "audio" => MessagePart::text(format!(
            "[the MCP tool returned audio ({}) that cannot be shown]",
            field("mimeType").unwrap_or("unknown type")
        )),
        other => MessagePart::text(format!(
            "[the MCP tool returned content of type '{other}' that cannot be shown]"
        )),
    }
}

/// Convert a tools/call result to ish tool output. A result without content is shown as its
/// JSON (for example a structured result only). A result with content and a
/// `structuredContent` that none of its text repeats (a server SHOULD repeat it there and need
/// not) ends with the structured content as JSON text, so that it is not dropped.
pub(crate) fn client_tool_output(result: &Value) -> ClientToolOutput {
    use ish_data_plane::types::MessagePart;
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut parts: Vec<_> = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(tool_content_part)
        .collect();
    if parts.is_empty() {
        parts.push(MessagePart::text(result.to_string()));
        return ClientToolOutput { is_error, parts };
    }
    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
        // in a text part as a whole, however it is spaced, or in its compact form within one
        // ("Result: {...}"); a bare number or string is not looked for within other text
        let compact = structured.to_string();
        let container = structured.is_object() || structured.is_array();
        let repeated = parts.iter().any(|part| match part {
            MessagePart::Text { text } => {
                (container && text.contains(&compact))
                    || serde_json::from_str::<Value>(text).is_ok_and(|said| said == *structured)
            }
            _ => false,
        });
        if !repeated {
            parts.push(MessagePart::text(structured.to_string()));
        }
    }
    ClientToolOutput { is_error, parts }
}

/// Convert a tools/call result to the text convenience form used by ish: the text of
/// `client_tool_output`.
pub fn client_tool_text(result: &Value) -> String {
    client_tool_output(result).text()
}

/// Route an MCP request. Host bindings execute the selected callable, then
/// return its JSON result through [`complete_server_result`]. Protocol
/// decisions and response formatting remain in Rust.
pub fn server_dispatch(
    request: &Value,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
) -> Value {
    server_dispatch_with_templates(
        request,
        server_name,
        server_version,
        tools,
        resources,
        &[],
        prompts,
        instructions,
    )
}

/// Route one request with explicit static resource templates.
#[allow(clippy::too_many_arguments)]
pub fn server_dispatch_with_templates(
    request: &Value,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    resource_templates: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
) -> Value {
    server_dispatch_paged(
        request,
        server_name,
        server_version,
        tools,
        resources,
        resource_templates,
        prompts,
        instructions,
        MCP_CATALOG_PAGE_SIZE,
    )
}

/// [`server_dispatch_with_templates`] serving catalog lists in pages of `page_size` items.
#[allow(clippy::too_many_arguments)]
pub fn server_dispatch_paged(
    request: &Value,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    resource_templates: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
    page_size: usize,
) -> Value {
    let page_size = page_size.max(1);
    let server_name = if server_name.is_empty() {
        "ish-mcp-server"
    } else {
        server_name
    };
    let server_version = if server_version.is_empty() {
        env!("CARGO_PKG_VERSION")
    } else {
        server_version
    };
    // A message without an id is never answered: it is a notification, or nothing a reply could name.
    if request
        .as_object()
        .is_some_and(|message| !message.contains_key("id"))
    {
        return json!({"action": "ignore"});
    }
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return json!({"action": "respond", "response": rpc_error(Some(Value::Null), -32600, "Invalid Request")});
    }
    let method = match request.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => {
            return json!({"action": "respond", "response": rpc_error(Some(Value::Null), -32600, "Invalid Request")})
        }
    };
    let id = request["id"].clone();
    // JSON-RPC request IDs may be strings or numbers. Reject null, booleans,
    // arrays, and objects instead of echoing invalid IDs into a response.
    if !id.is_string() && !id.is_number() {
        return json!({"action": "respond", "response": rpc_error(Some(Value::Null), -32600, "Invalid Request")});
    }
    if let Some(version) = request_protocol_version(request) {
        if version != MCP_MODERN_VERSION {
            return json!({"action": "respond", "response": rpc_error(Some(id), -32600, "Unsupported MCP protocol version")});
        }
        if request
            .pointer("/params/_meta/io.modelcontextprotocol~1clientCapabilities")
            .and_then(Value::as_object)
            .is_none()
        {
            return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Modern MCP requests require clientCapabilities")});
        }
    }
    let modern = is_modern(request) || method == "server/discover";
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_LEGACY_VERSION);
            let negotiated = if requested == MCP_LEGACY_VERSION || requested == MCP_OLDEST_VERSION {
                requested
            } else {
                MCP_LEGACY_VERSION
            };
            let mut capabilities = json!({"tools": {"listChanged": false}, "completions": {}});
            if !resources.is_empty() || !resource_templates.is_empty() {
                capabilities["resources"] = json!({"subscribe": false, "listChanged": false});
            }
            if !prompts.is_empty() {
                capabilities["prompts"] = json!({"listChanged": false});
            }
            let mut result = json!({
                "protocolVersion": negotiated,
                "capabilities": capabilities,
                "serverInfo": server_info(server_name, server_version),
            });
            if let Some(instructions) = instructions {
                result["instructions"] = Value::String(instructions.to_string());
            }
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        }
        "server/discover" => {
            let mut capabilities =
                json!({"tools": {"listChanged": false}, "completions": {}, "extensions": {}});
            if !resources.is_empty() || !resource_templates.is_empty() {
                capabilities["resources"] = json!({"subscribe": false, "listChanged": false});
            }
            if !prompts.is_empty() {
                capabilities["prompts"] = json!({"listChanged": false});
            }
            let mut result = json!({
                "supportedVersions": [MCP_MODERN_VERSION, MCP_LEGACY_VERSION, MCP_OLDEST_VERSION],
                "capabilities": capabilities,
                "ttlMs": 0,
                "cacheScope": "private",
            });
            if let Some(instructions) = instructions {
                result["instructions"] = Value::String(instructions.to_string());
            }
            result["_meta"] =
                json!({SERVER_INFO_META_KEY: server_info(server_name, server_version)});
            rpc_result(id, result, true, server_name, server_version)
        }
        "ping" => rpc_result(id, json!({}), modern, server_name, server_version),
        "tools/list" => {
            let mut normalized: Vec<Value> = tools
                .iter()
                .map(|tool| {
                    let mut tool = tool.clone();
                    if let Some(object) = tool.as_object_mut() {
                        if object.get("inputSchema").is_none_or(Value::is_null) {
                            object.insert(
                                "inputSchema".into(),
                                json!({"type": "object", "properties": {}}),
                            );
                        }
                        if object.get("description").is_none_or(Value::is_null) {
                            if let Some(name) = object.get("name").and_then(Value::as_str) {
                                object.insert(
                                    "description".into(),
                                    Value::String(format!("Tool {name}")),
                                );
                            }
                        }
                    }
                    tool
                })
                .collect();
            if modern {
                normalized.sort_by(|left, right| {
                    left.get("name")
                        .and_then(Value::as_str)
                        .cmp(&right.get("name").and_then(Value::as_str))
                });
            }
            let (page, next_cursor) = match catalog_page(&params, "tools", normalized, page_size) {
                Ok(page) => page,
                Err(message) => {
                    return json!({"action": "respond", "response": rpc_error(Some(id), -32602, message)});
                }
            };
            let mut result = json!({"tools": page});
            if let Some(next_cursor) = next_cursor {
                result["nextCursor"] = Value::String(next_cursor);
            }
            if modern {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            rpc_result(id, result, modern, server_name, server_version)
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(tool) = tools
                .iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
            else {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown tool")});
            };
            let _ = tool;
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !arguments.is_object() {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Tool arguments must be an object")});
            }
            if let Some(schema) = tool.get("inputSchema") {
                let validation_errors = crate::abi::validate_json(&arguments, schema);
                if !validation_errors.is_empty() {
                    return json!({"action": "respond", "response": rpc_error(
                        Some(id),
                        -32602,
                        &format!("Invalid tool arguments: {}", validation_errors.join("; ")),
                    )});
                }
            }
            if let Some(schema) = tool.get("outputSchema").filter(|schema| !schema.is_null()) {
                if !crate::abi::validate_schema(schema).is_empty() {
                    return json!({"action": "respond", "response": rpc_error(
                        Some(id),
                        -32602,
                        "Tool output schema is invalid or unsupported",
                    )});
                }
            }
            return json!({
                "action": "call_tool", "id": id, "name": name,
                "callback_id": format!("tool:{name}"),
                "arguments": arguments, "modern": modern,
                "output_schema": tool.get("outputSchema").cloned().unwrap_or(Value::Null),
            });
        }
        "resources/list" => {
            let mut listed = resources.to_vec();
            listed.iter_mut().for_each(|resource| {
                if let Some(object) = resource.as_object_mut() {
                    object.remove("read");
                }
            });
            if modern {
                listed.sort_by(|left, right| {
                    left.get("uri")
                        .and_then(Value::as_str)
                        .cmp(&right.get("uri").and_then(Value::as_str))
                });
            }
            let (page, next_cursor) = match catalog_page(&params, "resources", listed, page_size) {
                Ok(page) => page,
                Err(message) => {
                    return json!({"action": "respond", "response": rpc_error(Some(id), -32602, message)});
                }
            };
            let mut result = json!({"resources": page});
            if let Some(next_cursor) = next_cursor {
                result["nextCursor"] = Value::String(next_cursor);
            }
            if modern {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            rpc_result(id, result, modern, server_name, server_version)
        }
        "resources/templates/list" => {
            let mut listed: Vec<Value> = resource_templates
                .iter()
                .map(|template| {
                    let mut template = template.clone();
                    if let Some(object) = template.as_object_mut() {
                        object.remove("handler");
                    }
                    template
                })
                .collect();
            if modern {
                listed.sort_by(|left, right| {
                    left.get("uriTemplate")
                        .and_then(Value::as_str)
                        .cmp(&right.get("uriTemplate").and_then(Value::as_str))
                });
            }
            let (page, next_cursor) = match catalog_page(
                &params,
                "resource_templates",
                listed,
                page_size,
            ) {
                Ok(page) => page,
                Err(message) => {
                    return json!({"action": "respond", "response": rpc_error(Some(id), -32602, message)});
                }
            };
            let mut result = json!({"resourceTemplates": page});
            if let Some(next_cursor) = next_cursor {
                result["nextCursor"] = Value::String(next_cursor);
            }
            if modern {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            rpc_result(id, result, modern, server_name, server_version)
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let Some(resource) = resources
                .iter()
                .find(|resource| resource.get("uri").and_then(Value::as_str) == Some(uri))
            else {
                for template in resource_templates {
                    let Some(pattern) = template.get("uriTemplate").and_then(Value::as_str) else {
                        continue;
                    };
                    let arguments = match match_resource_template(pattern, uri) {
                        Ok(Some(arguments)) => arguments,
                        Ok(None) => continue,
                        Err(message) => {
                            return json!({"action": "respond", "response": rpc_error(Some(id), -32602, message)});
                        }
                    };
                    return json!({
                        "action": "read_resource",
                        "id": id,
                        "callback_id": format!("template:{pattern}"),
                        "uri": uri,
                        "modern": modern,
                        "name": template.get("name").cloned().unwrap_or(Value::Null),
                        "mime_type": template.get("mimeType").cloned().unwrap_or(Value::Null),
                        "arguments": arguments,
                        "template_uri": pattern,
                    });
                }
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown resource URI")});
            };
            return json!({"action": "read_resource", "id": id,
                "callback_id": format!("resource:{uri}"), "uri": uri, "modern": modern,
                "name": resource.get("name").cloned().unwrap_or(Value::Null),
                "mime_type": resource.get("mimeType").cloned().unwrap_or(Value::Null),
                "arguments": {}});
        }
        "prompts/list" => {
            let mut listed: Vec<Value> = prompts
                .iter()
                .map(|prompt| {
                    let mut prompt = prompt.clone();
                    if let Some(object) = prompt.as_object_mut() {
                        object.remove("handler");
                    }
                    prompt
                })
                .collect();
            if modern {
                listed.sort_by(|left, right| {
                    left.get("name")
                        .and_then(Value::as_str)
                        .cmp(&right.get("name").and_then(Value::as_str))
                });
            }
            let (page, next_cursor) = match catalog_page(&params, "prompts", listed, page_size) {
                Ok(page) => page,
                Err(message) => {
                    return json!({"action": "respond", "response": rpc_error(Some(id), -32602, message)});
                }
            };
            let mut result = json!({"prompts": page});
            if let Some(next_cursor) = next_cursor {
                result["nextCursor"] = Value::String(next_cursor);
            }
            if modern {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            rpc_result(id, result, modern, server_name, server_version)
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(prompt) = prompts
                .iter()
                .find(|prompt| prompt.get("name").and_then(Value::as_str) == Some(name))
            else {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown prompt")});
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !arguments.is_object() {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Prompt arguments must be an object")});
            }
            let definitions = prompt
                .get("arguments")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if arguments.as_object().is_some_and(|values| {
                values.iter().any(|(key, value)| {
                    !value.is_string()
                        || !definitions.iter().any(|definition| {
                            definition.get("name").and_then(Value::as_str) == Some(key)
                        })
                })
            }) {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Prompt arguments must be declared strings")});
            }
            for argument in definitions {
                if argument.get("required").and_then(Value::as_bool) == Some(true) {
                    let key = argument.get("name").and_then(Value::as_str).unwrap_or("");
                    if arguments.get(key).and_then(Value::as_str).is_none() {
                        return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Missing required prompt argument")});
                    }
                }
            }
            return json!({"action": "get_prompt", "id": id,
                "callback_id": format!("prompt:{name}"), "name": name,
                "prompt_description": prompt.get("description").cloned().unwrap_or(Value::Null),
                "arguments": arguments, "modern": modern});
        }
        "completion/complete" => {
            let Some(reference) = params.get("ref").filter(|value| value.is_object()) else {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Completion ref must be an object")});
            };
            let Some(argument) = params.get("argument").filter(|value| value.is_object()) else {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Completion argument must be an object")});
            };
            let Some(argument_name) = argument
                .get("name")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Completion argument requires a name")});
            };
            if argument.get("value").and_then(Value::as_str).is_none() {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Completion argument requires a string value")});
            }
            match reference.get("type").and_then(Value::as_str) {
                Some("ref/prompt") => {
                    let name = reference.get("name").and_then(Value::as_str).unwrap_or("");
                    let Some(prompt) = prompts
                        .iter()
                        .find(|prompt| prompt.get("name").and_then(Value::as_str) == Some(name))
                    else {
                        return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown completion prompt")});
                    };
                    let declared = prompt
                        .get("arguments")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .any(|definition| {
                            definition.get("name").and_then(Value::as_str) == Some(argument_name)
                        });
                    if !declared {
                        return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown completion prompt argument")});
                    }
                }
                Some("ref/resource") => {
                    let uri = reference.get("uri").and_then(Value::as_str).unwrap_or("");
                    let known = resources
                        .iter()
                        .any(|resource| resource.get("uri").and_then(Value::as_str) == Some(uri))
                        || resource_templates.iter().any(|template| {
                            template.get("uriTemplate").and_then(Value::as_str) == Some(uri)
                        });
                    if !known {
                        return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unknown completion resource")});
                    }
                }
                _ => {
                    return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Unsupported completion ref type")})
                }
            }
            let context = params.get("context").cloned().unwrap_or_else(|| json!({}));
            if !context.is_object()
                || context.get("arguments").is_some_and(|value| {
                    !value
                        .as_object()
                        .is_some_and(|arguments| arguments.values().all(Value::is_string))
                })
            {
                return json!({"action": "respond", "response": rpc_error(Some(id), -32602, "Completion context arguments must be an object of strings")});
            }
            return json!({"action": "complete", "id": id, "callback_id": "completion",
                "reference": reference, "argument": argument,
                "context": context, "modern": modern});
        }
        _ => {
            return json!({"action": "respond", "response": rpc_error(Some(id), -32601, "Method not found")})
        }
    };
    json!({"action": "respond", "response": response})
}

/// Parse and route one newline-delimited transport message. Malformed input
/// becomes a JSON-RPC parse error so transport adapters share the same rule.
pub fn server_dispatch_json(
    request_json: &str,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
) -> Value {
    server_dispatch_json_with_templates(
        request_json,
        server_name,
        server_version,
        tools,
        resources,
        &[],
        prompts,
        instructions,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn server_dispatch_json_with_templates(
    request_json: &str,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    resource_templates: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
) -> Value {
    server_dispatch_json_paged(
        request_json,
        server_name,
        server_version,
        tools,
        resources,
        resource_templates,
        prompts,
        instructions,
        MCP_CATALOG_PAGE_SIZE,
    )
}

/// [`server_dispatch_json_with_templates`] serving catalog lists in pages of `page_size` items.
#[allow(clippy::too_many_arguments)]
pub fn server_dispatch_json_paged(
    request_json: &str,
    server_name: &str,
    server_version: &str,
    tools: &[Value],
    resources: &[Value],
    resource_templates: &[Value],
    prompts: &[Value],
    instructions: Option<&str>,
    page_size: usize,
) -> Value {
    match serde_json::from_str::<Value>(request_json) {
        Ok(request) => server_dispatch_paged(
            &request,
            server_name,
            server_version,
            tools,
            resources,
            resource_templates,
            prompts,
            instructions,
            page_size,
        ),
        Err(_) => json!({
            "action": "respond",
            "response": rpc_error(None, -32700, "Parse error"),
        }),
    }
}

/// Build a tools/call response after the host runtime invokes the tool.
pub fn complete_tool_call(
    id: Value,
    text: &str,
    is_error: bool,
    modern: bool,
    server_name: &str,
    server_version: &str,
) -> Value {
    complete_tool_call_with_schema(
        id,
        json!({"content": [{"type": "text", "text": text}], "isError": is_error}),
        None,
        modern,
        server_name,
        server_version,
    )
}

/// Convert an SDK callback value into the shared MCP tool-result shape.
/// Existing MCP content objects pass through unchanged; ordinary values become
/// text or structured content according to the registered output schema.
pub fn prepare_tool_result(
    value: Value,
    output_schema: Option<&Value>,
    is_error: bool,
) -> Result<Value, String> {
    let mut result = if value.get("content").is_some() {
        value
    } else if output_schema.is_some() && !is_error {
        let structured = if value.is_object() {
            value
        } else {
            json!({"value": value})
        };
        json!({
            "content": [{"type":"text", "text":structured.to_string()}],
            "structuredContent": structured
        })
    } else {
        let text = value
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string());
        json!({"content": [{"type":"text", "text":text}]})
    };
    if is_error {
        result["isError"] = Value::Bool(true);
    }
    normalize_tool_result(result)
}

/// Complete a host tool call and validate structured content against its
/// registered output schema when one was supplied.
pub fn complete_tool_call_with_schema(
    id: Value,
    result: Value,
    output_schema: Option<&Value>,
    modern: bool,
    server_name: &str,
    server_version: &str,
) -> Value {
    let normalized = match normalize_tool_result(result) {
        Ok(result) => result,
        Err(message) => return rpc_error(Some(id), -32603, &message),
    };
    if normalized.get("isError").and_then(Value::as_bool) != Some(true) {
        if let Some(schema) = output_schema {
            let Some(structured) = normalized.get("structuredContent") else {
                return rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": "Tool output is missing structured content required by outputSchema"}], "isError": true}),
                    modern,
                    server_name,
                    server_version,
                );
            };
            if !crate::abi::validate_json(structured, schema).is_empty() {
                return rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": "Tool output failed validation"}], "isError": true}),
                    modern,
                    server_name,
                    server_version,
                );
            }
        }
    }
    rpc_result(id, normalized, modern, server_name, server_version)
}

/// Wrap a host callback result in the negotiated MCP JSON-RPC envelope.
#[allow(clippy::too_many_arguments)]
pub fn complete_server_result(
    id: Value,
    result: Value,
    kind: &str,
    resource_uri: Option<&str>,
    prompt_description: Option<&str>,
    modern: bool,
    cacheable: bool,
    server_name: &str,
    server_version: &str,
) -> Result<Value, String> {
    let mut result =
        normalize_server_callback_result(kind, result, resource_uri, prompt_description)?;
    if modern && cacheable {
        if let Some(object) = result.as_object_mut() {
            object.insert("ttlMs".into(), json!(0));
            object.insert("cacheScope".into(), json!("private"));
        }
    }
    Ok(rpc_result(id, result, modern, server_name, server_version))
}

/// Finish an MCP host callback using the action selected by the Rust dispatcher.
/// Callback selection and user-code invocation stay in the host; response kind,
/// error envelopes, output normalization, and schema checks stay here.
pub fn complete_server_callback(
    action: &Value,
    result: Value,
    callback_error: bool,
    error_message: &str,
    server_name: &str,
    server_version: &str,
) -> Result<Value, String> {
    let id = action
        .get("id")
        .cloned()
        .ok_or_else(|| "MCP callback action is missing id".to_string())?;
    let action_name = action
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "MCP callback action is missing action".to_string())?;
    let modern = action
        .get("modern")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let server_name = if server_name.is_empty() {
        "ish-mcp-server"
    } else {
        server_name
    };
    let server_version = if server_version.is_empty() {
        env!("CARGO_PKG_VERSION")
    } else {
        server_version
    };

    match action_name {
        "call_tool" => {
            let output_schema = action.get("output_schema").filter(|value| !value.is_null());
            let tool_result = if callback_error {
                prepare_tool_result(
                    Value::String(format!("Error executing tool: {error_message}")),
                    output_schema,
                    true,
                )?
            } else {
                prepare_tool_result(result, output_schema, false)?
            };
            Ok(complete_tool_call_with_schema(
                id,
                tool_result,
                output_schema,
                modern,
                server_name,
                server_version,
            ))
        }
        "read_resource" | "get_prompt" | "complete" => {
            if callback_error {
                let message = match action_name {
                    "read_resource" => "Resource read failed",
                    "get_prompt" => "Prompt generation failed",
                    _ => "Completion provider failed",
                };
                return Ok(server_error(id, -32603, message));
            }
            let (kind, resource_uri, prompt_description, cacheable) = match action_name {
                "read_resource" => (
                    "resource",
                    action.get("uri").and_then(Value::as_str),
                    None,
                    true,
                ),
                "get_prompt" => (
                    "prompt",
                    None,
                    action.get("prompt_description").and_then(Value::as_str),
                    false,
                ),
                _ => ("completion", None, None, false),
            };
            match complete_server_result(
                id.clone(),
                result,
                kind,
                resource_uri,
                prompt_description,
                modern,
                cacheable,
                server_name,
                server_version,
            ) {
                Ok(response) => Ok(response),
                Err(_) => {
                    let message = match action_name {
                        "read_resource" => "Resource read failed",
                        "get_prompt" => "Prompt generation failed",
                        _ => "Completion provider failed",
                    };
                    Ok(server_error(id, -32603, message))
                }
            }
        }
        _ => Err(format!("Unsupported MCP callback action '{action_name}'")),
    }
}

fn normalize_server_callback_result(
    kind: &str,
    result: Value,
    resource_uri: Option<&str>,
    prompt_description: Option<&str>,
) -> Result<Value, String> {
    match kind {
        "resource" => {
            let result = if let Some(text) = result.as_str() {
                let uri = resource_uri.ok_or("resource result is missing its URI")?;
                json!({"contents": [{"uri": uri, "text": text}]})
            } else if let (Some(bytes), Some(uri)) =
                (result.get("bytes").and_then(Value::as_array), resource_uri)
            {
                let bytes = bytes
                    .iter()
                    .map(|value| {
                        value
                            .as_u64()
                            .filter(|byte| *byte <= u8::MAX as u64)
                            .map(|byte| byte as u8)
                            .ok_or_else(|| {
                                "resource bytes must be an array of integers from 0 to 255"
                                    .to_string()
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let blob = base64::engine::general_purpose::STANDARD.encode(bytes);
                json!({"contents": [{"uri": uri, "mimeType": result.get("mime_type").or_else(|| result.get("mimeType")).and_then(Value::as_str).unwrap_or("application/octet-stream"), "blob": blob}]})
            } else if let (Some(blob), Some(uri)) = (
                result
                    .get("blob")
                    .or_else(|| result.get("base64"))
                    .and_then(Value::as_str),
                resource_uri,
            ) {
                json!({"contents": [{"uri": uri, "mimeType": result.get("mime_type").or_else(|| result.get("mimeType")).and_then(Value::as_str).unwrap_or("application/octet-stream"), "blob": blob}]})
            } else {
                result
            };
            let contents = result
                .get("contents")
                .and_then(Value::as_array)
                .ok_or("resource result must contain a contents array")?;
            for item in contents {
                let has_text = item.get("text").and_then(Value::as_str).is_some();
                let has_blob = item.get("blob").and_then(Value::as_str).is_some();
                if item.get("uri").and_then(Value::as_str).is_none()
                    || has_text == has_blob
                    || item.get("mimeType").is_some_and(|mime| !mime.is_string())
                {
                    return Err("resource contents require a URI, exactly one text/blob body, and an optional string mimeType".into());
                }
            }
            Ok(result)
        }
        "prompt" => {
            let mut result = if let Some(messages) = result.as_array() {
                let mut result = json!({"messages": messages});
                if let Some(description) = prompt_description {
                    result["description"] = Value::String(description.to_string());
                }
                result
            } else {
                result
            };
            if let (Some(description), Some(object)) = (prompt_description, result.as_object_mut())
            {
                object
                    .entry("description")
                    .or_insert_with(|| Value::String(description.to_string()));
            }
            let messages = result
                .get("messages")
                .and_then(Value::as_array)
                .ok_or("prompt result must contain a messages array")?;
            for message in messages {
                if !matches!(
                    message.get("role").and_then(Value::as_str),
                    Some("user" | "assistant")
                ) || message.get("content").and_then(Value::as_object).is_none()
                {
                    return Err(
                        "prompt messages require a user/assistant role and content object".into(),
                    );
                }
            }
            Ok(result)
        }
        "completion" => {
            let mut result = if let Some(values) = result.as_array() {
                json!({"completion": {"values": values}})
            } else {
                result
            };
            let completion = result
                .get_mut("completion")
                .and_then(Value::as_object_mut)
                .ok_or("completion result must contain a completion object")?;
            let values = completion
                .get("values")
                .and_then(Value::as_array)
                .ok_or("completion result must contain a values array")?;
            if values.iter().any(|value| !value.is_string()) {
                return Err("completion values must be strings".into());
            }
            if values.len() > 100 {
                return Err("completion result cannot contain more than 100 values".into());
            }
            if completion.get("total").is_some_and(|total| {
                total
                    .as_u64()
                    .is_none_or(|total| total < values.len() as u64)
            }) {
                return Err(
                    "completion total must be an unsigned count no smaller than values length"
                        .into(),
                );
            }
            if completion
                .get("hasMore")
                .is_some_and(|more| !more.is_boolean())
            {
                return Err("completion hasMore must be a boolean".into());
            }
            Ok(result)
        }
        "tool" => normalize_tool_result(result),
        "generic" => Ok(result),
        _ => Err(format!("unsupported MCP server result kind '{kind}'")),
    }
}

/// Normalize and validate the result returned by an MCP tool callback.
/// String callbacks remain convenient for simple servers, while structured
/// callbacks can return the full MCP result including structured content.
fn normalize_tool_result(result: Value) -> Result<Value, String> {
    let result = if let Some(text) = result.as_str() {
        json!({"content": [{"type": "text", "text": text}]})
    } else {
        result
    };
    let object = result
        .as_object()
        .ok_or("tool result must be a string or an object")?;
    let content = object
        .get("content")
        .and_then(Value::as_array)
        .ok_or("tool result must contain a content array")?;
    if object
        .get("isError")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err("tool result isError must be a boolean".into());
    }
    if object
        .get("structuredContent")
        .is_some_and(|value| !value.is_object())
    {
        return Err("tool structuredContent must be an object".into());
    }
    for block in content {
        let kind = block.get("type").and_then(Value::as_str);
        let valid = match kind {
            Some("text") => block.get("text").and_then(Value::as_str).is_some(),
            Some("image" | "audio") => {
                block.get("data").and_then(Value::as_str).is_some()
                    && block.get("mimeType").and_then(Value::as_str).is_some()
            }
            Some("resource_link") => {
                block.get("uri").and_then(Value::as_str).is_some()
                    && block.get("name").and_then(Value::as_str).is_some()
            }
            Some("resource") => block.get("resource").is_some_and(Value::is_object),
            _ => false,
        };
        if !valid {
            return Err("tool result contains an invalid MCP content block".into());
        }
    }
    let mut result = result;
    result
        .as_object_mut()
        .expect("tool result object was checked above")
        .entry("isError")
        .or_insert(Value::Bool(false));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A result's `structuredContent` is not dropped when its content does not repeat it: it
    /// follows the content as JSON text. When a text part is that JSON (however it is spaced)
    /// nothing is added, and a result without content is its JSON as before.
    #[test]
    fn structured_content_that_no_text_repeats_follows_the_content() {
        let text = |result: Value| client_tool_text(&result);
        assert_eq!(
            text(json!({"content": [{"type": "text", "text": "3 rows"}],
                        "structuredContent": {"rows": [1, 2, 3]}})),
            "3 rows\n{\"rows\":[1,2,3]}"
        );
        assert_eq!(
            text(
                json!({"content": [{"type": "text", "text": "{ \"rows\": [1, 2, 3] }"}],
                        "structuredContent": {"rows": [1, 2, 3]}})
            ),
            "{ \"rows\": [1, 2, 3] }"
        );
        assert_eq!(
            text(
                json!({"content": [{"type": "text", "text": "Result: {\"rows\":[1,2,3]}"}],
                        "structuredContent": {"rows": [1, 2, 3]}})
            ),
            "Result: {\"rows\":[1,2,3]}"
        );
        assert_eq!(
            text(json!({"content": [{"type": "text", "text": "3 rows"}], "structuredContent": 3})),
            "3 rows\n3"
        );
        assert_eq!(
            text(json!({"content": [{"type": "text", "text": "done"}], "structuredContent": null})),
            "done"
        );
        assert_eq!(
            text(json!({"content": [], "structuredContent": {"ok": true}})),
            "{\"content\":[],\"structuredContent\":{\"ok\":true}}"
        );
    }

    #[test]
    fn client_rejects_malformed_json_rpc_response_envelopes() {
        for response in [
            json!({"id": 1, "result": {}}),
            json!({"jsonrpc": "1.0", "id": 1, "result": {}}),
            json!({"jsonrpc": "2.0", "result": {}}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": -1, "message": "bad"}}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": "bad", "message": "bad"}}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1}}),
            json!({"jsonrpc": "2.0", "id": {}, "result": {}}),
        ] {
            assert!(client_result(&response).is_err(), "accepted {response}");
        }
        assert_eq!(
            client_result_for_id(
                &json!({"jsonrpc": "2.0", "id": "req-1", "result": {"ok": true}}),
                Some(&json!("req-1")),
            )
            .unwrap(),
            json!({"ok": true})
        );
    }

    #[test]
    fn resource_binary_arrays_are_base64_encoded_in_rust() {
        let response = complete_server_result(
            json!(7),
            json!({"bytes": [0, 127, 255, 10], "mime_type": "application/octet-stream"}),
            "resource",
            Some("file://payload"),
            None,
            false,
            false,
            "ish-mcp-server",
            "1.0.0",
        )
        .unwrap();
        assert_eq!(
            response["result"]["contents"][0],
            json!({
                "uri": "file://payload",
                "mimeType": "application/octet-stream",
                "blob": "AH//Cg=="
            })
        );

        let invalid = complete_server_result(
            json!(7),
            json!({"bytes": [256], "mime_type": "application/octet-stream"}),
            "resource",
            Some("file://payload"),
            None,
            false,
            false,
            "ish-mcp-server",
            "1.0.0",
        );
        assert_eq!(
            invalid.unwrap_err(),
            "resource bytes must be an array of integers from 0 to 255"
        );
    }

    #[test]
    fn notification_prefix_with_id_is_treated_as_a_request() {
        let notification = json!({"jsonrpc":"2.0", "method":"notifications/initialized"});
        let request_with_id =
            json!({"jsonrpc":"2.0", "id":7, "method":"notifications/initialized"});
        assert_eq!(
            server_dispatch(&notification, "ish", "1", &[], &[], &[], None)["action"],
            "ignore"
        );
        let dispatched = server_dispatch(&request_with_id, "ish", "1", &[], &[], &[], None);
        assert_eq!(dispatched["action"], "respond");
        assert_eq!(dispatched["response"]["id"], 7);
        assert_eq!(dispatched["response"]["error"]["code"], -32601);
    }

    #[test]
    fn server_rejects_invalid_json_rpc_ids_without_echoing_them() {
        for invalid_id in [json!(null), json!(true), json!([]), json!({"x": 1})] {
            let request = json!({
                "jsonrpc": "2.0",
                "id": invalid_id,
                "method": "ping"
            });
            let dispatched = server_dispatch(&request, "ish", "1", &[], &[], &[], None);
            assert_eq!(dispatched["action"], "respond");
            assert_eq!(dispatched["response"]["error"]["code"], -32600);
            assert_eq!(dispatched["response"]["id"], Value::Null);
        }
    }

    #[test]
    fn a_message_without_an_id_is_never_answered() {
        for message in [
            json!({"jsonrpc": "2.0", "method": "ping"}),
            json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "x"}}),
            json!({"jsonrpc": "2.0", "method": "no/such"}),
            json!({"jsonrpc": "1.0", "method": "ping"}),
            json!({"jsonrpc": "2.0", "result": {}}),
            json!({"method": 7}),
        ] {
            let dispatched = server_dispatch(&message, "ish", "1", &[], &[], &[], None);
            assert_eq!(dispatched, json!({"action": "ignore"}), "{message}");
        }
    }

    #[test]
    fn tool_dispatch_validates_arguments_against_rust_owned_input_schema() {
        let tools = vec![json!({
            "name": "lookup",
            "inputSchema": {
                "type": "object",
                "properties": {"query": {"type": "string", "minLength": 2}},
                "required": ["query"],
                "additionalProperties": false
            }
        })];
        let valid = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"lookup", "arguments":{"query":"rust"}}});
        let action = server_dispatch(&valid, "ish", "1", &tools, &[], &[], None);
        assert_eq!(action["action"], "call_tool");

        for arguments in [
            json!({}),
            json!({"query":""}),
            json!({"query":"ok", "extra":true}),
        ] {
            let request = json!({"jsonrpc":"2.0", "id":2, "method":"tools/call", "params":{"name":"lookup", "arguments":arguments}});
            let action = server_dispatch(&request, "ish", "1", &tools, &[], &[], None);
            assert_eq!(action["action"], "respond");
            assert_eq!(action["response"]["error"]["code"], -32602);
            assert!(action["response"]["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("Invalid tool arguments:"));
        }

        let null_arguments = json!({"jsonrpc":"2.0", "id":5, "method":"tools/call", "params":{"name":"lookup", "arguments":null}});
        let action = server_dispatch(&null_arguments, "ish", "1", &tools, &[], &[], None);
        assert_eq!(action["response"]["error"]["code"], -32602);
        assert_eq!(
            action["response"]["error"]["message"],
            "Tool arguments must be an object"
        );

        let missing_arguments =
            json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"lookup"}});
        let action = server_dispatch(&missing_arguments, "ish", "1", &tools, &[], &[], None);
        assert_eq!(action["response"]["error"]["code"], -32602);
        assert!(action["response"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("query: required property is missing"));

        let unknown_keyword_tools = vec![json!({
            "name": "unsupported",
            "inputSchema": {"type":"object", "anyOf": [{"type":"object"}]}
        })];
        let unknown_keyword_request = json!({"jsonrpc":"2.0", "id":4, "method":"tools/call", "params":{"name":"unsupported", "arguments":{}}});
        let action = server_dispatch(
            &unknown_keyword_request,
            "ish",
            "1",
            &unknown_keyword_tools,
            &[],
            &[],
            None,
        );
        assert_eq!(action["response"]["error"]["code"], -32602);
        assert!(action["response"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unsupported schema keyword 'anyOf'"));
    }

    #[test]
    fn static_server_catalogs_paginate_with_typed_opaque_cursors() {
        let tools: Vec<_> = (0..MCP_CATALOG_PAGE_SIZE + 1)
            .map(|index| json!({"name": format!("tool-{index:03}")}))
            .collect();
        let resources: Vec<_> = (0..MCP_CATALOG_PAGE_SIZE + 1)
            .map(|index| json!({"uri": format!("file://resource-{index:03}"), "read": "host callback"}))
            .collect();
        let prompts: Vec<_> = (0..MCP_CATALOG_PAGE_SIZE + 1)
            .map(|index| json!({"name": format!("prompt-{index:03}"), "handler": "host callback"}))
            .collect();

        for (method, key, kind, catalog) in [
            ("tools/list", "tools", "tools", tools.as_slice()),
            (
                "resources/list",
                "resources",
                "resources",
                resources.as_slice(),
            ),
            ("prompts/list", "prompts", "prompts", prompts.as_slice()),
        ] {
            let mut params = json!({"_meta": {
                "io.modelcontextprotocol/protocolVersion": MCP_MODERN_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }});
            let first = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params});
            let first_response =
                server_dispatch(&first, "ish", "1", catalog, catalog, catalog, None);
            let first_result = &first_response["response"]["result"];
            assert_eq!(
                first_result[key].as_array().unwrap().len(),
                MCP_CATALOG_PAGE_SIZE
            );
            let cursor = first_result["nextCursor"].as_str().unwrap().to_string();
            assert_eq!(cursor, encode_catalog_cursor(kind, MCP_CATALOG_PAGE_SIZE));

            params["cursor"] = Value::String(cursor);
            let next = json!({"jsonrpc":"2.0", "id":2, "method":method, "params":params});
            let next_response = server_dispatch(&next, "ish", "1", catalog, catalog, catalog, None);
            let next_result = &next_response["response"]["result"];
            assert_eq!(next_result[key].as_array().unwrap().len(), 1);
            assert!(!first_result[key]
                .as_array()
                .unwrap()
                .contains(&next_result[key][0]));
            assert!(next_result.get("nextCursor").is_none());
        }

        for cursor in [
            json!(4),
            json!(encode_catalog_cursor("resources", 2)),
            json!("ish1.2121"),
        ] {
            let request =
                json!({"jsonrpc":"2.0", "id":3, "method":"tools/list", "params":{"cursor":cursor}});
            let response = server_dispatch(&request, "ish", "1", &tools, &[], &[], None);
            assert_eq!(response["response"]["error"]["code"], -32602);
        }
    }

    #[test]
    fn resource_read_routes_to_host_and_lists_only_resource_metadata() {
        let resources = vec![json!({
            "uri": "file://guide",
            "name": "guide",
            "mimeType": "text/plain",
            "read": "host callback marker"
        })];
        let request = json!({"jsonrpc":"2.0", "id":1, "method":"resources/read", "params":{"uri":"file://guide"}});
        let action = server_dispatch(&request, "ish", "1", &[], &resources, &[], None);
        assert_eq!(action["action"], "read_resource");
        assert_eq!(action["uri"], "file://guide");

        let request = json!({"jsonrpc":"2.0", "id":2, "method":"resources/list", "params":{}});
        let action = server_dispatch(&request, "ish", "1", &[], &resources, &[], None);
        assert_eq!(
            action["response"]["result"]["resources"][0]["uri"],
            "file://guide"
        );
        assert!(action["response"]["result"]["resources"][0]
            .get("read")
            .is_none());
    }

    #[test]
    fn resource_template_list_returns_public_metadata_and_paginates() {
        let templates = vec![
            json!({"uriTemplate":"file://{path}", "name":"file", "mimeType":"text/plain", "handler":"private callback"}),
            json!({"uriTemplate":"https://{host}/docs/{path}", "name":"docs", "handler":"private callback"}),
        ];
        let request =
            json!({"jsonrpc":"2.0", "id":1, "method":"resources/templates/list", "params":{}});
        let action =
            server_dispatch_with_templates(&request, "ish", "1", &[], &[], &templates, &[], None);
        let listed = &action["response"]["result"]["resourceTemplates"];
        assert_eq!(listed.as_array().unwrap().len(), 2);
        assert_eq!(listed[0]["uriTemplate"], "file://{path}");
        assert!(listed[0].get("handler").is_none());

        let request = json!({"jsonrpc":"2.0", "id":2, "method":"resources/templates/list", "params":{"cursor":4}});
        let action =
            server_dispatch_with_templates(&request, "ish", "1", &[], &[], &templates, &[], None);
        assert_eq!(action["response"]["error"]["code"], -32602);

        let request = json!({"jsonrpc":"2.0", "id":3, "method":"resources/read", "params":{"uri":"file://docs/my%20guide.md"}});
        let action =
            server_dispatch_with_templates(&request, "ish", "1", &[], &[], &templates, &[], None);
        assert_eq!(action["action"], "read_resource");
        assert_eq!(action["template_uri"], "file://{path}");
        assert_eq!(action["arguments"]["path"], "docs/my guide.md");

        let request = json!({"jsonrpc":"2.0", "id":4, "method":"resources/read", "params":{"uri":"https://example.test/docs/guide"}});
        let action =
            server_dispatch_with_templates(&request, "ish", "1", &[], &[], &templates, &[], None);
        assert_eq!(action["arguments"]["host"], "example.test");
        assert_eq!(action["arguments"]["path"], "guide");
    }

    #[test]
    fn a_resource_template_capture_may_hold_the_text_that_follows_it() {
        let matched = |template: &str, uri: &str| {
            match_resource_template(template, uri)
                .unwrap()
                .map(Value::Object)
        };
        assert_eq!(
            matched("file:///{path}/meta", "file:///a/meta/b/meta"),
            Some(json!({"path": "a/meta/b"}))
        );
        assert_eq!(
            matched("x:{a}/{b}", "x:1/2/3"),
            Some(json!({"a": "1", "b": "2/3"}))
        );
        assert_eq!(
            matched("x:{a}-{b}.json", "x:1-2.json-3.json"),
            Some(json!({"a": "1", "b": "2.json-3"}))
        );
        // The literal is also inside an escape, which no capture may cut.
        assert_eq!(
            matched("x:{a}2{b}", "x:q%C3%A92r"),
            Some(json!({"a": "q\u{e9}", "b": "r"}))
        );
        assert_eq!(matched("x:{a}/end", "x:1/end/more"), None);
        assert_eq!(matched("x:{a}/end", "x:/end"), None);
        assert_eq!(matched("x:{a}", "x:%C3"), None);
        assert_eq!(matched("x:{a}", "x:%ED%A0%80"), None);
    }

    /// A URI that almost matches a template with many variables is refused in polynomial time.
    #[test]
    fn a_resource_template_with_many_variables_is_refused_quickly() {
        let template = format!(
            "x:{}y",
            (0..30).map(|i| format!("{{v{i}}}a")).collect::<String>()
        );
        let uri = format!("x:{}", "a".repeat(5_000));
        let began = std::time::Instant::now();
        assert_eq!(match_resource_template(&template, &uri), Ok(None));
        assert!(began.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn resource_template_matching_rejects_ambiguous_or_unescaped_values() {
        assert!(match_resource_template("file://{first}{second}", "file://guide").is_err());
        let templates = vec![json!({"uriTemplate":"file://docs/{path}", "name":"docs"})];
        let ambiguous = json!({"jsonrpc":"2.0", "id":1, "method":"resources/read", "params":{"uri":"file://docs/guide"}});
        let action =
            server_dispatch_with_templates(&ambiguous, "ish", "1", &[], &[], &templates, &[], None);
        assert_eq!(action["arguments"]["path"], "guide");

        for uri in ["file://docs/guide?raw=1", "file://docs/guide%ZZ"] {
            let request =
                json!({"jsonrpc":"2.0", "id":2, "method":"resources/read", "params":{"uri":uri}});
            let action = server_dispatch_with_templates(
                &request,
                "ish",
                "1",
                &[],
                &[],
                &templates,
                &[],
                None,
            );
            assert_eq!(action["response"]["error"]["code"], -32602, "{uri}");
        }

        let encoded = json!({"jsonrpc":"2.0", "id":3, "method":"resources/read", "params":{"uri":"file://docs/guide%3Fraw%3D1"}});
        let action =
            server_dispatch_with_templates(&encoded, "ish", "1", &[], &[], &templates, &[], None);
        assert_eq!(action["arguments"]["path"], "guide?raw=1");
    }

    #[test]
    fn prompt_dispatch_checks_required_string_arguments() {
        let prompts = vec![json!({
            "name":"review",
            "arguments":[{"name":"code", "required":true}]
        })];
        let missing = json!({"jsonrpc":"2.0", "id":1, "method":"prompts/get", "params":{"name":"review", "arguments":{}}});
        let action = server_dispatch(&missing, "ish", "1", &[], &[], &prompts, None);
        assert_eq!(action["response"]["error"]["code"], -32602);

        let valid = json!({"jsonrpc":"2.0", "id":2, "method":"prompts/get", "params":{"name":"review", "arguments":{"code":"fn main() {}"}}});
        let action = server_dispatch(&valid, "ish", "1", &[], &[], &prompts, None);
        assert_eq!(action["action"], "get_prompt");
        assert_eq!(action["arguments"]["code"], "fn main() {}");
    }

    #[test]
    fn prompt_completion_adds_declared_description_to_object_results() {
        let result = normalize_server_callback_result(
            "prompt",
            json!({"messages":[{"role":"user","content":{"type":"text","text":"Review"}}]}),
            None,
            Some("Review a topic"),
        )
        .unwrap();
        assert_eq!(result["description"], "Review a topic");

        let result_with_description = normalize_server_callback_result(
            "prompt",
            json!({"description":"Custom","messages":[{"role":"user","content":{"type":"text","text":"Review"}}]}),
            None,
            Some("Declared"),
        )
        .unwrap();
        assert_eq!(result_with_description["description"], "Custom");
    }

    #[test]
    fn completion_dispatch_validates_prompt_refs_context_and_callback_result() {
        let prompts = vec![json!({"name":"search", "arguments":[{"name":"query"}]})];
        let valid = json!({"jsonrpc":"2.0", "id":9, "method":"completion/complete", "params":{
            "ref":{"type":"ref/prompt", "name":"search"},
            "argument":{"name":"query", "value":"ru"},
            "context":{"arguments":{"scope":"all"}}
        }});
        let action = server_dispatch(&valid, "ish", "1", &[], &[], &prompts, None);
        assert_eq!(action["action"], "complete");
        assert_eq!(action["argument"]["value"], "ru");

        let unknown = json!({"jsonrpc":"2.0", "id":10, "method":"completion/complete", "params":{
            "ref":{"type":"ref/prompt", "name":"search"}, "argument":{"name":"missing", "value":"x"}
        }});
        let rejected = server_dispatch(&unknown, "ish", "1", &[], &[], &prompts, None);
        assert_eq!(rejected["response"]["error"]["code"], -32602);

        for invalid in [
            json!(["rust", 3]),
            json!({"completion":{"values":["x"], "total":0}}),
            json!({"completion":{"values":["x"], "hasMore":"yes"}}),
            json!({"completion":{"values": vec!["x"; 101]}}),
        ] {
            assert!(normalize_server_callback_result("completion", invalid, None, None).is_err());
        }
        let normalized =
            normalize_server_callback_result("completion", json!(["rust", "ruby"]), None, None)
                .unwrap();
        assert_eq!(
            normalized,
            json!({"completion":{"values":["rust", "ruby"]}})
        );
    }

    #[test]
    fn client_catalog_normalizes_tools_resources_and_prompts() {
        let response =
            json!({"tools":[{"name":"t"}], "resources":[{"uri":"r"}], "prompts":[{"name":"p"}]});
        assert_eq!(client_catalog(&response, "tools").unwrap().len(), 1);
        assert_eq!(
            client_catalog(&response, "resources").unwrap()[0]["uri"],
            "r"
        );
        assert_eq!(
            client_catalog(&response, "prompts").unwrap()[0]["name"],
            "p"
        );
        assert!(client_catalog(&response, "unknown").is_err());
    }

    #[test]
    fn client_catalog_page_extracts_opaque_cursor_and_rejects_bad_shape() {
        let page = json!({"resources":[{"uri":"r"}], "nextCursor":"opaque-token"});
        let (items, cursor) = client_catalog_page(&page, "resources").unwrap();
        assert_eq!(items[0]["uri"], "r");
        assert_eq!(cursor.as_deref(), Some("opaque-token"));
        assert_eq!(
            client_catalog_page(&json!({"prompts":[]}), "prompts")
                .unwrap()
                .1,
            None
        );
        assert!(client_catalog_page(&json!({"tools":[], "nextCursor":4}), "tools").is_err());
        assert!(client_catalog_page(&json!({"tools":[], "nextCursor":null}), "tools").is_err());
    }

    #[test]
    fn client_catalog_continuation_rejects_loops_and_caps_pages() {
        assert!(!client_catalog_continue(None, &[], 64).unwrap());
        assert!(client_catalog_continue(Some("next"), &[], 1).unwrap());
        assert!(client_catalog_continue(Some("next"), &["next".into()], 1).is_err());
        assert!(client_catalog_continue(Some("next"), &[], MCP_MAX_CATALOG_PAGES).is_err());
    }

    #[test]
    fn callback_results_are_validated_before_protocol_completion() {
        assert!(complete_server_result(
            json!(1),
            json!("text body"),
            "resource",
            None,
            None,
            false,
            false,
            "ish",
            "1",
        )
        .is_err());
        assert!(complete_server_result(
            json!(1),
            json!([{"role":"system", "content":{"type":"text", "text":"bad role"}}]),
            "prompt",
            None,
            None,
            false,
            false,
            "ish",
            "1",
        )
        .is_err());
        let resource = complete_server_result(
            json!(1),
            json!("guide text"),
            "resource",
            Some("docs://guide"),
            None,
            true,
            true,
            "ish",
            "1",
        )
        .unwrap();
        assert_eq!(resource["result"]["contents"][0]["text"], "guide text");
        assert_eq!(resource["result"]["ttlMs"], 0);
    }

    #[test]
    fn tool_callback_results_support_structured_content_and_validate_blocks() {
        let response = complete_server_result(
            json!(3),
            json!({
                "content": [{"type": "text", "text": "done"}],
                "structuredContent": {"ok": true},
                "isError": false
            }),
            "tool",
            None,
            None,
            false,
            false,
            "ish",
            "1",
        )
        .unwrap();
        assert_eq!(response["result"]["structuredContent"]["ok"], true);
        assert_eq!(response["result"]["isError"], false);

        let text = complete_server_result(
            json!(4),
            json!("plain text"),
            "tool",
            None,
            None,
            false,
            false,
            "ish",
            "1",
        )
        .unwrap();
        assert_eq!(text["result"]["content"][0]["text"], "plain text");
        assert_eq!(text["result"]["isError"], false);

        let explicit_error = complete_server_result(
            json!(6),
            json!({"content": [{"type": "text", "text": "failed"}], "isError": true}),
            "tool",
            None,
            None,
            false,
            false,
            "ish",
            "1",
        )
        .unwrap();
        assert_eq!(explicit_error["result"]["isError"], true);

        for invalid in [
            json!({"content": [{"type": "text"}]}),
            json!({"content": [], "isError": "false"}),
            json!({"content": [], "structuredContent": [1, 2]}),
        ] {
            assert!(complete_server_result(
                json!(5),
                invalid,
                "tool",
                None,
                None,
                false,
                false,
                "ish",
                "1",
            )
            .is_err());
        }
    }

    #[test]
    fn callback_values_use_one_shared_mcp_tool_result_conversion() {
        let text = prepare_tool_result(json!("ok"), None, false).unwrap();
        assert_eq!(text["content"][0]["text"], "ok");

        let number = prepare_tool_result(json!(7), None, false).unwrap();
        assert_eq!(number["content"][0]["text"], "7");

        let schema = json!({"type":"object", "properties":{"count":{"type":"integer"}}});
        let structured = prepare_tool_result(json!({"count":3}), Some(&schema), false).unwrap();
        assert_eq!(structured["content"][0]["text"], "{\"count\":3}");
        assert_eq!(structured["structuredContent"]["count"], 3);

        let existing = json!({"content":[{"type":"text","text":"already encoded"}],"structuredContent":{"ok":true}});
        let mut expected_existing = existing.clone();
        expected_existing["isError"] = Value::Bool(false);
        assert_eq!(
            prepare_tool_result(existing, Some(&schema), false).unwrap(),
            expected_existing
        );

        let failed = prepare_tool_result(json!("callback failed"), Some(&schema), true).unwrap();
        assert_eq!(failed["content"][0]["text"], "callback failed");
        assert_eq!(failed["isError"], true);
        assert!(failed.get("structuredContent").is_none());
    }

    #[test]
    fn tool_output_schema_is_carried_to_rust_completion_and_enforced() {
        let tools = [json!({
            "name": "lookup",
            "inputSchema": {"type": "object"},
            "outputSchema": {
                "type": "object",
                "properties": {"count": {"type": "integer"}},
                "required": ["count"]
            }
        })];
        let action = server_dispatch(
            &json!({"jsonrpc":"2.0", "id":7, "method":"tools/call", "params":{"name":"lookup", "arguments":{}}}),
            "ish",
            "1",
            &tools,
            &[],
            &[],
            None,
        );
        let schema = action.get("output_schema").expect("schema context");
        let valid = complete_tool_call_with_schema(
            json!(7),
            json!({"content":[{"type":"text", "text":"{\\\"count\\\":2}"}], "structuredContent":{"count":2}}),
            Some(schema),
            false,
            "ish",
            "1",
        );
        assert_eq!(valid["result"]["structuredContent"]["count"], 2);

        let invalid = complete_tool_call_with_schema(
            json!(7),
            json!({"content":[{"type":"text", "text":"bad"}], "structuredContent":{"count":"two"}}),
            Some(schema),
            false,
            "ish",
            "1",
        );
        assert_eq!(invalid["result"]["isError"], true);
        assert!(invalid.to_string().contains("failed validation"));
        assert!(!invalid.to_string().contains("outputSchema"));

        let missing = complete_tool_call_with_schema(
            json!(7),
            json!({"content":[{"type":"text", "text":"text-only"}]}),
            Some(schema),
            false,
            "ish",
            "1",
        );
        assert_eq!(missing["result"]["isError"], true);
        assert!(!missing.to_string().contains("properties"));
    }

    #[test]
    fn unsupported_tool_output_schema_is_rejected_before_host_dispatch() {
        let invalid_schemas = [
            json!({
                "type": "object",
                "properties": {"value": {"anyOf": [{"type": "string"}, {"type": "integer"}]}}
            }),
            json!({"type": ["made-up-type"]}),
            json!({"type": "string", "pattern": "("}),
        ];
        for (index, output_schema) in invalid_schemas.into_iter().enumerate() {
            let tools = [json!({
                "name": "lookup",
                "inputSchema": {"type": "object"},
                "outputSchema": output_schema
            })];
            let action = server_dispatch(
                &json!({"jsonrpc":"2.0", "id":index, "method":"tools/call", "params":{"name":"lookup", "arguments":{}}}),
                "ish",
                "1",
                &tools,
                &[],
                &[],
                None,
            );

            assert_eq!(action["action"], "respond");
            assert_eq!(action["response"]["error"]["code"], -32602);
            assert_eq!(
                action["response"]["error"]["message"],
                "Tool output schema is invalid or unsupported"
            );
        }
    }

    #[test]
    fn rust_dispatch_plan_completes_tool_callback_and_owns_tool_error_shape() {
        let action = json!({
            "action": "call_tool",
            "callback_id": "tool:lookup",
            "id": 42,
            "modern": false,
            "output_schema": {"type":"object", "properties":{"value":{"type":"integer"}}}
        });
        let success = complete_server_callback(&action, json!({"value":7}), false, "", "ish", "1")
            .expect("complete successful callback");
        assert_eq!(success["id"], 42);
        assert_eq!(success["result"]["structuredContent"]["value"], 7);
        assert_eq!(success["result"]["isError"], false);

        let failure =
            complete_server_callback(&action, Value::Null, true, "handler failed", "ish", "1")
                .expect("complete failed callback");
        assert_eq!(failure["result"]["isError"], true);
        assert!(failure["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("handler failed"));
    }

    #[test]
    fn rust_dispatch_plan_completes_resource_and_canonical_callback_failures() {
        let action = json!({
            "action":"read_resource", "callback_id":"resource:file:///guide",
            "id":"resource-1", "uri":"file:///guide", "modern":true
        });
        let success = complete_server_callback(&action, json!("guide text"), false, "", "ish", "1")
            .expect("complete resource callback");
        assert_eq!(success["result"]["contents"][0]["text"], "guide text");
        assert_eq!(success["result"]["ttlMs"], 0);

        let failure = complete_server_callback(
            &action,
            Value::Null,
            true,
            "host-specific detail must not change the protocol error",
            "ish",
            "1",
        )
        .expect("complete failed resource callback");
        assert_eq!(failure["error"]["message"], "Resource read failed");

        let invalid_resource = complete_server_callback(
            &action,
            json!({"contents":[{"uri":"file:///guide","text":4}]}),
            false,
            "",
            "ish",
            "1",
        )
        .expect("invalid callback output is a protocol error response");
        assert_eq!(invalid_resource["error"]["code"], -32603);
        assert_eq!(invalid_resource["error"]["message"], "Resource read failed");

        let completion_action = json!({
            "action":"complete", "id":2, "modern":false
        });
        let invalid_completion = complete_server_callback(
            &completion_action,
            json!({"completion":{"values":[1]}}),
            false,
            "",
            "ish",
            "1",
        )
        .expect("invalid callback output is a protocol error response");
        assert_eq!(invalid_completion["error"]["code"], -32603);
        assert_eq!(
            invalid_completion["error"]["message"],
            "Completion provider failed"
        );
    }
}

//! Core events ↔ ACP messages.
//!
//! Standard mapping (ACP's own messages): `token`/`thought` → `agent_message_chunk` /
//! `agent_thought_chunk`; `tool_start` → `tool_call`; `tool_update` / `tool_end` →
//! `tool_call_update`; `plan` → `plan`; `available_commands` → `available_commands_update`;
//! `mode_changed` → `current_mode_update`; `permission_requested` → the agent-to-client request
//! `session/request_permission`; `turn_end` → the `session/prompt` response.
//!
//! Every other core event travels in `_meta.ish` attached to a standard update during a turn, or as
//! the `_ish/session_event` notification between turns. Every standard message also carries
//! `_meta.ish.event` (id, sequence, kind and the payload members ACP cannot hold), so a client can
//! rebuild the exact core event; a client that ignores `_meta` loses only that.

use crate::events::{
    kind, ConfigOption, ContentPart, CoreEvent, McpServerSpec, Mode, NameValue, StopReason,
    UiError, UiErrorCode,
};
use serde_json::{json, Map, Value};

/// One ACP message ish sends for a core event.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// `session/update` params (`{sessionId, update}`).
    Update(Value),
    /// `session/request_permission` params, plus the core request id it answers.
    Permission { request_id: String, params: Value },
    /// `_ish/session_event` params (`{sessionId, event}`): no standard counterpart.
    Extension(Value),
}

/// Maps a session's events to ACP messages in order. In live mode, extension events wait to ride
/// on the next standard update (or the prompt response); in replay mode they are sent as
/// `_ish/session_event` at once.
#[derive(Debug, Default)]
pub struct Mapper {
    pending_ext: Vec<Value>,
    replay: bool,
    /// request_id → the recorded outcome (replay only).
    outcomes: std::collections::HashMap<String, Value>,
}

impl Mapper {
    pub fn live() -> Self {
        Self::default()
    }

    /// A mapper for `session/load`'s replay of `events` (history view). Recorded permission
    /// outcomes are looked up so a historical request is replayed as its tool call's update.
    pub fn replay(events: &[CoreEvent]) -> Self {
        let mut outcomes = std::collections::HashMap::new();
        for event in events {
            if event.kind == kind::PERMISSION_RESOLVED {
                if let Some(id) = event.payload_str("request_id") {
                    outcomes.insert(id.to_string(), event.payload.clone());
                }
            }
        }
        Self {
            pending_ext: Vec::new(),
            replay: true,
            outcomes,
        }
    }

    /// Map one event. May return nothing (queued) or one message.
    pub fn map(&mut self, event: &CoreEvent) -> Vec<Outbound> {
        let session_id = &event.session_id;
        let standard = match event.kind.as_str() {
            kind::TOKEN => Some(chunk_update("agent_message_chunk", event)),
            kind::THOUGHT => Some(chunk_update("agent_thought_chunk", event)),
            kind::TOOL_START => Some(tool_call_update_for_start(event)),
            kind::TOOL_UPDATE | kind::TOOL_END => Some(tool_call_update(event)),
            kind::PLAN => Some(plan_update(event)),
            kind::AVAILABLE_COMMANDS => Some(commands_update(event)),
            kind::MODE_CHANGED => Some(json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": event.payload_str("mode").unwrap_or("auto"),
            })),
            kind::TURN_START if self.replay => Some(user_chunks_update(event)),
            kind::PERMISSION_REQUESTED => {
                if self.replay {
                    return vec![Outbound::Update(self.replayed_permission(event))];
                }
                return vec![Outbound::Permission {
                    request_id: event.payload_str("request_id").unwrap_or("").to_string(),
                    params: permission_params(event),
                }];
            }
            _ => None,
        };
        match standard {
            Some(mut update) => {
                let mut ish = Map::new();
                ish.insert("event".into(), event_meta(event, standard_extra(event)));
                if !self.pending_ext.is_empty() {
                    ish.insert(
                        "ext".into(),
                        Value::Array(std::mem::take(&mut self.pending_ext)),
                    );
                }
                update["_meta"] = json!({"ish": Value::Object(ish)});
                vec![Outbound::Update(
                    json!({"sessionId": session_id, "update": update}),
                )]
            }
            None => {
                if self.replay {
                    vec![Outbound::Extension(
                        json!({"sessionId": session_id, "event": event.to_json()}),
                    )]
                } else {
                    self.pending_ext.push(event.to_json());
                    Vec::new()
                }
            }
        }
    }

    /// Extension events still waiting (flush them as `_ish/session_event` between turns, or put
    /// them in the prompt response's `_meta.ish.ext`).
    pub fn take_pending(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.pending_ext)
    }

    fn replayed_permission(&self, event: &CoreEvent) -> Value {
        let request_id = event.payload_str("request_id").unwrap_or("");
        let tool_call_id = event.payload_str("tool_call_id").unwrap_or("");
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_call_id,
        });
        let mut ish = Map::new();
        ish.insert("event".into(), event_meta(event, Value::Null));
        ish.insert(
            "permission".into(),
            self.outcomes
                .get(request_id)
                .cloned()
                .unwrap_or(Value::Null),
        );
        update["_meta"] = json!({"ish": Value::Object(ish)});
        json!({"sessionId": event.session_id, "update": update})
    }
}

fn event_meta(event: &CoreEvent, extra: Value) -> Value {
    let mut meta = json!({
        "event_id": event.event_id,
        "sequence": event.sequence,
        "kind": event.kind,
        "time_ms": event.time_ms,
    });
    if let Some(parent) = &event.parent_tool_call_id {
        meta["parent_tool_call_id"] = json!(parent);
    }
    if let Some(child) = event.child_sequence {
        meta["child_sequence"] = json!(child);
    }
    if !extra.is_null() {
        meta["extra"] = extra;
    }
    meta
}

/// Payload members the standard ACP message cannot carry.
fn standard_extra(event: &CoreEvent) -> Value {
    let p = &event.payload;
    let pick = |keys: &[&str]| {
        let mut out = Map::new();
        for key in keys {
            if let Some(value) = p.get(*key) {
                out.insert((*key).to_string(), value.clone());
            }
        }
        if out.is_empty() {
            Value::Null
        } else {
            Value::Object(out)
        }
    };
    match event.kind.as_str() {
        kind::TOKEN | kind::THOUGHT => pick(&["attempt"]),
        kind::TOOL_END => pick(&["status", "name", "kind", "raw_output_path", "duration_ms"]),
        kind::TOOL_UPDATE => pick(&["status", "name"]),
        kind::AVAILABLE_COMMANDS => Value::Null,
        _ => Value::Null,
    }
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn chunk_update(name: &str, event: &CoreEvent) -> Value {
    json!({
        "sessionUpdate": name,
        "content": text_block(event.payload_str("text").unwrap_or("")),
    })
}

fn user_chunks_update(event: &CoreEvent) -> Value {
    let parts = event.payload.get("prompt").and_then(Value::as_array);
    let text = parts
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default();
    json!({"sessionUpdate": "user_message_chunk", "content": text_block(&text)})
}

fn locations_json(payload: &Value) -> Value {
    payload
        .get("locations")
        .cloned()
        .unwrap_or_else(|| json!([]))
}

fn tool_call_update_for_start(event: &CoreEvent) -> Value {
    let p = &event.payload;
    let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": p.get("id").and_then(Value::as_str).unwrap_or(""),
        "name": name,
        "title": p.get("title").and_then(Value::as_str).unwrap_or(name),
        "kind": p.get("kind").and_then(Value::as_str).unwrap_or("other"),
        "status": "in_progress",
        "rawInput": p.get("arguments").cloned().unwrap_or(Value::Null),
        "locations": locations_json(p),
    })
}

/// ACP tool call status for an ish status.
pub fn acp_status(status: &str) -> &'static str {
    match status {
        "pending" => "pending",
        "in_progress" | "running" => "in_progress",
        "completed" => "completed",
        _ => "failed",
    }
}

fn tool_call_update(event: &CoreEvent) -> Value {
    let p = &event.payload;
    let status =
        p.get("status")
            .and_then(Value::as_str)
            .unwrap_or(if event.kind == kind::TOOL_END {
                "completed"
            } else {
                "in_progress"
            });
    let mut content = Vec::new();
    if let Some(diff) = p.get("diff").filter(|d| d.is_object()) {
        let mut item = json!({
            "type": "diff",
            "path": diff.get("path").cloned().unwrap_or(Value::Null),
            "newText": diff.get("new_text").cloned().unwrap_or(json!("")),
        });
        if let Some(old) = diff.get("old_text").filter(|o| !o.is_null()) {
            item["oldText"] = old.clone();
        }
        content.push(item);
    }
    if let Some(result) = p.get("result") {
        let text = match result {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        content.push(json!({"type": "content", "content": text_block(&text)}));
    }
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": p.get("id").and_then(Value::as_str).unwrap_or(""),
        "status": acp_status(status),
        "content": content,
        "locations": locations_json(p),
    });
    if let Some(kind) = p.get("kind").and_then(Value::as_str) {
        update["kind"] = json!(kind);
    }
    if let Some(result) = p.get("result") {
        update["rawOutput"] = result.clone();
    }
    update
}

fn plan_update(event: &CoreEvent) -> Value {
    json!({
        "sessionUpdate": "plan",
        "entries": event.payload.get("entries").cloned().unwrap_or_else(|| json!([])),
    })
}

fn commands_update(event: &CoreEvent) -> Value {
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": event.payload.get("commands").cloned().unwrap_or_else(|| json!([])),
    })
}

fn permission_params(event: &CoreEvent) -> Value {
    let p = &event.payload;
    let tool = p.get("tool").and_then(Value::as_str).unwrap_or("tool");
    let options: Vec<Value> = p
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|option| {
            json!({
                "optionId": option.get("option_id").cloned().unwrap_or(Value::Null),
                "name": option.get("name").cloned().unwrap_or(Value::Null),
                "kind": option.get("kind").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    json!({
        "sessionId": event.session_id,
        "toolCall": {
            "toolCallId": p.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
            "title": p.get("title").and_then(Value::as_str).unwrap_or(tool),
            "name": tool,
            "kind": p.get("kind").and_then(Value::as_str).unwrap_or("other"),
            "status": "pending",
            "rawInput": p.get("arguments").cloned().unwrap_or(Value::Null),
            "locations": locations_json(p),
        },
        "options": options,
        "_meta": {"ish": {"event": event_meta(event, json!({"request_id": p.get("request_id")}))}},
    })
}

/// The `session/prompt` response for a turn that ended with `turn_end` (`None` when the stop
/// reason maps to a JSON-RPC error: see [`StopReason::acp`]).
pub fn prompt_response(turn_end: &CoreEvent, ext: Vec<Value>) -> Result<Value, UiError> {
    let reason_text = turn_end.payload_str("stop_reason").unwrap_or("finished");
    let reason = StopReason::parse(reason_text).unwrap_or(StopReason::Finished);
    let stop = reason.acp().map_err(|code| {
        let message = turn_end
            .payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(match code {
                UiErrorCode::ContextOverflow => "the context window overflowed",
                UiErrorCode::Interrupted => "the turn was interrupted",
                _ => "the model call failed",
            })
            .to_string();
        UiError::new(code, message)
            .with_details(json!({"stop_reason": reason.as_str(), "event": turn_end.to_json()}))
    })?;
    let mut ish = json!({"stop_reason": reason.as_str(), "event": turn_end.to_json()});
    if !ext.is_empty() {
        ish["ext"] = Value::Array(ext);
    }
    Ok(json!({"stopReason": stop, "_meta": {"ish": ish}}))
}

// ----- reverse mapping (checks, clients) -----

/// Rebuild the core event a standard `session/update` params value (or a `session/request_permission`
/// params value) stands for, from its standard members plus `_meta.ish.event`. Returns `None` for an
/// update ish did not produce (no `_meta.ish.event`).
pub fn update_to_core(params: &Value) -> Option<CoreEvent> {
    let (update, session_id) = if let Some(update) = params.get("update") {
        (update, params.get("sessionId")?.as_str()?)
    } else {
        (params.get("toolCall")?, params.get("sessionId")?.as_str()?)
    };
    let meta = update
        .get("_meta")
        .or_else(|| params.get("_meta"))?
        .get("ish")?
        .get("event")?;
    let extra = meta.get("extra").cloned().unwrap_or(Value::Null);
    let extra_get = |key: &str| extra.get(key).cloned();
    let kind = meta.get("kind")?.as_str()?.to_string();
    let mut payload = Map::new();
    match kind.as_str() {
        kind::TOKEN | kind::THOUGHT => {
            payload.insert(
                "text".into(),
                update
                    .pointer("/content/text")
                    .cloned()
                    .unwrap_or(json!("")),
            );
            if let Some(attempt) = extra_get("attempt") {
                payload.insert("attempt".into(), attempt);
            }
        }
        kind::TOOL_START => {
            payload.insert("id".into(), update.get("toolCallId")?.clone());
            payload.insert(
                "name".into(),
                update.get("name").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "kind".into(),
                update.get("kind").cloned().unwrap_or(json!("other")),
            );
            payload.insert(
                "title".into(),
                update.get("title").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "arguments".into(),
                update.get("rawInput").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "locations".into(),
                update.get("locations").cloned().unwrap_or(json!([])),
            );
        }
        kind::TOOL_UPDATE | kind::TOOL_END => {
            payload.insert("id".into(), update.get("toolCallId")?.clone());
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra {
                    payload.insert(key.clone(), value.clone());
                }
            }
            if let Some(kind) = update.get("kind") {
                payload.insert("kind".into(), kind.clone());
            }
            payload.insert(
                "locations".into(),
                update.get("locations").cloned().unwrap_or(json!([])),
            );
            if let Some(raw) = update.get("rawOutput") {
                payload.insert("result".into(), raw.clone());
            }
            if let Some(diff) = update
                .get("content")
                .and_then(Value::as_array)
                .and_then(|items| items.iter().find(|i| i.get("type") == Some(&json!("diff"))))
            {
                payload.insert(
                    "diff".into(),
                    json!({
                        "path": diff.get("path"),
                        "old_text": diff.get("oldText").cloned().unwrap_or(Value::Null),
                        "new_text": diff.get("newText"),
                    }),
                );
            }
        }
        kind::PLAN => {
            payload.insert(
                "entries".into(),
                update.get("entries").cloned().unwrap_or(json!([])),
            );
        }
        kind::AVAILABLE_COMMANDS => {
            payload.insert(
                "commands".into(),
                update
                    .get("availableCommands")
                    .cloned()
                    .unwrap_or(json!([])),
            );
        }
        kind::MODE_CHANGED => {
            payload.insert("mode".into(), update.get("currentModeId")?.clone());
        }
        kind::PERMISSION_REQUESTED => {
            let tool_call = update;
            payload.insert(
                "request_id".into(),
                extra_get("request_id").unwrap_or(Value::Null),
            );
            payload.insert("tool_call_id".into(), tool_call.get("toolCallId")?.clone());
            payload.insert(
                "tool".into(),
                tool_call.get("name").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "arguments".into(),
                tool_call.get("rawInput").cloned().unwrap_or(Value::Null),
            );
            let options: Vec<Value> = params
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|o| json!({"option_id": o.get("optionId"), "name": o.get("name"), "kind": o.get("kind")}))
                .collect();
            payload.insert("options".into(), Value::Array(options));
        }
        _ => return None,
    }
    Some(CoreEvent {
        event_id: meta.get("event_id")?.as_str()?.to_string(),
        session_id: session_id.to_string(),
        sequence: meta.get("sequence")?.as_u64()?,
        kind,
        payload: Value::Object(payload),
        time_ms: meta.get("time_ms").and_then(Value::as_i64).unwrap_or(0),
        parent_tool_call_id: meta
            .get("parent_tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        child_sequence: meta.get("child_sequence").and_then(Value::as_u64),
    })
}

/// Core events carried in `_meta.ish` (`ext` lists on updates, a prompt response's `event` and
/// `ext`) and `_ish/session_event` params: the events with no standard counterpart.
pub fn extension_events(value: &Value) -> Vec<CoreEvent> {
    let mut out = Vec::new();
    let parse = |v: &Value| serde_json::from_value::<CoreEvent>(v.clone()).ok();
    if let Some(event) = value.get("event").filter(|e| e.get("payload").is_some()) {
        out.extend(parse(event));
    }
    for ext in value
        .get("ext")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.extend(parse(ext));
    }
    out
}

// ----- inbound -----

/// ACP content blocks → ish content parts.
pub fn parts_from_blocks(blocks: &Value) -> Result<Vec<ContentPart>, UiError> {
    let Some(blocks) = blocks.as_array() else {
        return Err(UiError::invalid_request(
            "prompt must be an array of content blocks",
        ));
    };
    let mut parts = Vec::new();
    for block in blocks {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let get = |key: &str| block.get(key).and_then(Value::as_str).map(str::to_string);
        parts.push(match kind {
            "text" => ContentPart::Text {
                text: get("text").unwrap_or_default(),
            },
            "image" => ContentPart::Image {
                data: get("data").unwrap_or_default(),
                mime_type: get("mimeType").unwrap_or_default(),
                uri: get("uri"),
            },
            "resource_link" => ContentPart::ResourceLink {
                uri: get("uri").unwrap_or_default(),
                name: get("name").unwrap_or_default(),
                mime_type: get("mimeType"),
                description: get("description"),
            },
            "resource" => {
                let resource = block.get("resource").cloned().unwrap_or(Value::Null);
                let r = |key: &str| {
                    resource
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                ContentPart::Resource {
                    uri: r("uri").unwrap_or_default(),
                    text: r("text"),
                    blob: r("blob"),
                    mime_type: r("mimeType"),
                }
            }
            other => {
                return Err(UiError::invalid_request(format!(
                    "unsupported prompt content block type '{other}'"
                )))
            }
        });
    }
    Ok(parts)
}

/// ish content parts → ACP content blocks (clients, tests).
pub fn blocks_from_parts(parts: &[ContentPart]) -> Value {
    Value::Array(
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => json!({"type": "text", "text": text}),
                ContentPart::Image {
                    data,
                    mime_type,
                    uri,
                } => {
                    let mut block = json!({"type": "image", "data": data, "mimeType": mime_type});
                    if let Some(uri) = uri {
                        block["uri"] = json!(uri);
                    }
                    block
                }
                ContentPart::ResourceLink {
                    uri,
                    name,
                    mime_type,
                    description,
                } => {
                    let mut block = json!({"type": "resource_link", "uri": uri, "name": name});
                    if let Some(m) = mime_type {
                        block["mimeType"] = json!(m);
                    }
                    if let Some(d) = description {
                        block["description"] = json!(d);
                    }
                    block
                }
                ContentPart::Resource {
                    uri,
                    text,
                    blob,
                    mime_type,
                } => {
                    let mut resource = json!({"uri": uri});
                    if let Some(t) = text {
                        resource["text"] = json!(t);
                    }
                    if let Some(b) = blob {
                        resource["blob"] = json!(b);
                    }
                    if let Some(m) = mime_type {
                        resource["mimeType"] = json!(m);
                    }
                    json!({"type": "resource", "resource": resource})
                }
            })
            .collect(),
    )
}

/// `mcpServers` of `session/new` / `session/load`.
pub fn mcp_servers_from_acp(servers: &Value) -> Result<Vec<McpServerSpec>, UiError> {
    let Some(list) = servers.as_array() else {
        return Ok(Vec::new());
    };
    let pairs = |value: Option<&Value>| -> Vec<NameValue> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(NameValue {
                    name: item.get("name")?.as_str()?.to_string(),
                    value: item.get("value")?.as_str()?.to_string(),
                })
            })
            .collect()
    };
    let mut out = Vec::new();
    for server in list {
        let name = server
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let spec = match server.get("type").and_then(Value::as_str) {
            Some(kind @ ("http" | "sse")) => McpServerSpec {
                name,
                transport: kind.to_string(),
                command: None,
                args: Vec::new(),
                env: Vec::new(),
                url: server
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                headers: pairs(server.get("headers")),
            },
            _ => McpServerSpec {
                name,
                transport: "stdio".into(),
                command: server
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                args: server
                    .get("args")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect(),
                env: pairs(server.get("env")),
                url: None,
                headers: Vec::new(),
            },
        };
        spec.validate()?;
        out.push(spec);
    }
    Ok(out)
}

/// ACP `mcpServers` for a spec list (tests, ACP clients).
pub fn mcp_servers_to_acp(specs: &[McpServerSpec]) -> Value {
    let pairs = |items: &[NameValue]| {
        Value::Array(
            items
                .iter()
                .map(|p| json!({"name": p.name, "value": p.value}))
                .collect(),
        )
    };
    Value::Array(
        specs
            .iter()
            .map(|s| match s.transport.as_str() {
                "stdio" => json!({"name": s.name, "command": s.command, "args": s.args, "env": pairs(&s.env)}),
                kind => json!({"type": kind, "name": s.name, "url": s.url, "headers": pairs(&s.headers)}),
            })
            .collect(),
    )
}

// ----- responses -----

/// `session/new` / `session/load` modes member.
pub fn modes_state(current: Mode) -> Value {
    json!({
        "currentModeId": current.as_str(),
        "availableModes": [
            {"id": "auto", "name": "Auto", "description": "Every tool runs."},
            {"id": "ask", "name": "Ask", "description": "Ask before tools that change files or run commands."},
            {"id": "readonly", "name": "Read-only", "description": "Only tools that do not change anything are available."},
        ],
    })
}

/// The ACP `configOptions` for ish options. ACP has selects and booleans: `enum` options become
/// selects, `bool` options booleans; a free-text `string` option has no ACP form and is left out
/// (it stays readable and settable through `_meta`-free ish controls).
pub fn config_options_acp(options: &[ConfigOption]) -> Value {
    let mut out = Vec::new();
    for option in options {
        match option.value_type.as_str() {
            "enum" => out.push(json!({
                "id": option.key,
                "name": option.name,
                "description": option.description,
                "type": "select",
                "currentValue": option.value,
                "options": option.allowed_values.iter().map(|v| {
                    let text = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
                    json!({"value": text, "name": text})
                }).collect::<Vec<_>>(),
            })),
            "bool" => out.push(json!({
                "id": option.key,
                "name": option.name,
                "description": option.description,
                "type": "boolean",
                "currentValue": option.value,
            })),
            _ => {}
        }
    }
    Value::Array(out)
}

/// `initialize` result. `auth_env_names` lists one `env_var` method per credential variable.
pub fn initialize_result(
    agent_name: &str,
    agent_version: &str,
    auth_env_names: &[String],
) -> Value {
    let auth_methods: Vec<Value> = auth_env_names
        .iter()
        .map(|name| {
            json!({
                "id": format!("env_var:{name}"),
                "name": format!("Set {name}"),
                "description": format!("Set the {name} environment variable for the agent process."),
                "type": "env_var",
                "vars": [{"name": name, "label": name, "secret": true}],
            })
        })
        .collect();
    json!({
        "protocolVersion": super::PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "mcpCapabilities": {"http": true, "sse": false},
        },
        "authMethods": auth_methods,
        "agentInfo": {"name": agent_name, "title": agent_name, "version": agent_version},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, sequence: u64, payload: Value) -> CoreEvent {
        CoreEvent {
            event_id: CoreEvent::event_id_for("s1", sequence),
            session_id: "s1".into(),
            sequence,
            kind: kind.into(),
            payload,
            time_ms: 1,
            parent_tool_call_id: None,
            child_sequence: None,
        }
    }

    #[test]
    fn standard_events_round_trip_through_acp() {
        let events = vec![
            event(kind::TOKEN, 1, json!({"text": "hi", "attempt": 1})),
            event(
                kind::TOOL_START,
                2,
                json!({"id": "c1", "name": "edit", "kind": "edit", "title": "edit a.rs",
                       "arguments": {"path": "a.rs"}, "locations": [{"path": "a.rs"}]}),
            ),
            event(
                kind::TOOL_END,
                3,
                json!({"id": "c1", "name": "edit", "status": "completed", "result": "ok",
                       "kind": "edit", "locations": [{"path": "a.rs"}],
                       "diff": {"path": "a.rs", "old_text": "a", "new_text": "b"}}),
            ),
            event(
                kind::PLAN,
                4,
                json!({"entries": [{"content": "x", "priority": "medium", "status": "pending"}]}),
            ),
            event(kind::MODE_CHANGED, 5, json!({"mode": "ask"})),
        ];
        let mut mapper = Mapper::live();
        for original in events {
            let out = mapper.map(&original);
            let Outbound::Update(params) = &out[0] else {
                panic!("expected update")
            };
            let rebuilt = update_to_core(params).expect("rebuilds");
            assert_eq!(rebuilt.kind, original.kind);
            assert_eq!(rebuilt.sequence, original.sequence);
            assert_eq!(rebuilt.payload, original.payload, "{}", original.kind);
        }
    }

    #[test]
    fn extension_events_ride_on_the_next_update() {
        let mut mapper = Mapper::live();
        assert!(mapper
            .map(&event(kind::USAGE, 1, json!({"total_tokens": 3})))
            .is_empty());
        let out = mapper.map(&event(kind::TOKEN, 2, json!({"text": "a", "attempt": 1})));
        let Outbound::Update(params) = &out[0] else {
            panic!()
        };
        let ext = &params["update"]["_meta"]["ish"]["ext"];
        assert_eq!(ext[0]["kind"], "usage");
    }

    #[test]
    fn permission_request_is_an_agent_request_and_replay_is_a_tool_update() {
        let requested = event(
            kind::PERMISSION_REQUESTED,
            4,
            json!({"request_id": "r1", "tool_call_id": "c1", "tool": "bash",
                   "arguments": {"command": "ls"}, "options": crate::events::permission_options()}),
        );
        let mut live = Mapper::live();
        let Outbound::Permission { request_id, params } = &live.map(&requested)[0] else {
            panic!()
        };
        assert_eq!(request_id, "r1");
        assert_eq!(params["options"][0]["optionId"], "allow_once");
        let rebuilt = update_to_core(params).unwrap();
        assert_eq!(rebuilt.payload["request_id"], "r1");

        let resolved = event(
            kind::PERMISSION_RESOLVED,
            5,
            json!({"request_id": "r1", "outcome": "interrupted"}),
        );
        let mut replay = Mapper::replay(&[requested.clone(), resolved]);
        let Outbound::Update(update) = &replay.map(&requested)[0] else {
            panic!("replay must not request")
        };
        assert_eq!(update["update"]["sessionUpdate"], "tool_call_update");
        assert_eq!(
            update["update"]["_meta"]["ish"]["permission"]["outcome"],
            "interrupted"
        );
    }

    #[test]
    fn prompt_response_maps_stop_reasons_and_errors() {
        let end = |reason: &str| event(kind::TURN_END, 9, json!({"stop_reason": reason}));
        let ok = prompt_response(&end("max_turns"), vec![]).unwrap();
        assert_eq!(ok["stopReason"], "max_turn_requests");
        assert_eq!(ok["_meta"]["ish"]["stop_reason"], "max_turns");
        let err = prompt_response(&end("interrupted"), vec![]).unwrap_err();
        assert_eq!(err.code, UiErrorCode::Interrupted);
    }

    /// Every core event kind has a defined ACP form (standard message, `_meta.ish` extension or
    /// `_ish/session_event`), and every standard message validates against the official schema.
    #[cfg(feature = "acp-validate")]
    #[test]
    fn every_core_event_kind_maps_and_validates_against_the_schema() {
        use crate::acp::schema::{Direction, Validator};
        let samples: Vec<(&str, Value)> = vec![
            (
                kind::TURN_START,
                json!({"turn_id": "t", "prompt": [{"type": "text", "text": "hi"}]}),
            ),
            (kind::TOKEN, json!({"text": "a", "attempt": 1})),
            (kind::THOUGHT, json!({"text": "hmm", "attempt": 1})),
            (
                kind::TOOL_START,
                json!({"id": "c", "name": "read", "kind": "read", "title": "read a", "arguments": {"path": "a"}, "locations": [{"path": "a", "line": 3}]}),
            ),
            (
                kind::TOOL_UPDATE,
                json!({"id": "c", "status": "in_progress", "result": "partial"}),
            ),
            (
                kind::TOOL_END,
                json!({"id": "c", "name": "edit", "status": "completed", "kind": "edit", "locations": [], "result": "ok", "diff": {"path": "a", "old_text": null, "new_text": "b"}}),
            ),
            (
                kind::PLAN,
                json!({"entries": [{"content": "a", "priority": "medium", "status": "in_progress"}]}),
            ),
            (kind::USAGE, json!({"total_tokens": 3})),
            (kind::MODE_CHANGED, json!({"mode": "readonly"})),
            (
                kind::CONFIG_CHANGED,
                json!({"key": "k", "value": "v", "options": []}),
            ),
            (
                kind::AVAILABLE_COMMANDS,
                json!({"commands": [{"name": "x", "description": "does x"}]}),
            ),
            (
                kind::BACKGROUND_JOB_STARTED,
                json!({"job_id": "j", "pid": 1, "command": "c", "started_at": 1}),
            ),
            (
                kind::BACKGROUND_JOB_ENDED,
                json!({"job_id": "j", "exit_code": null, "signal": "SIGTERM"}),
            ),
            (
                kind::COMPACTION,
                json!({"before_tokens": 10, "after_tokens": 2, "summary": "s", "archive_id": "a"}),
            ),
            (kind::STREAM_RETRY, json!({"attempt": 2})),
            (
                kind::WARNING,
                json!({"code": "thinking_skipped", "message": "m"}),
            ),
            (
                kind::ERROR,
                json!({"code": "model_failure", "message": "m"}),
            ),
            (
                kind::PERMISSION_REQUESTED,
                json!({"request_id": "r", "tool_call_id": "c", "tool": "bash", "arguments": {}, "options": crate::events::permission_options()}),
            ),
            (
                kind::PERMISSION_RESOLVED,
                json!({"request_id": "r", "outcome": "allow_once"}),
            ),
            (
                kind::TURN_END,
                json!({"stop_reason": "finished", "result": {}}),
            ),
            (kind::SESSION_CLOSED, json!({"reason": "closed"})),
        ];
        assert_eq!(samples.len(), kind::ALL.len(), "a sample for every kind");
        let mut validator = Validator::new();
        let mut live = Mapper::live();
        let mut next_id = 1;
        for (index, (name, payload)) in samples.into_iter().enumerate() {
            let event = event(name, index as u64 + 1, payload);
            for out in live.map(&event) {
                match out {
                    Outbound::Update(params) => validator
                        .validate(
                            Direction::AgentToClient,
                            &crate::acp::jsonrpc::notification("session/update", params),
                        )
                        .unwrap_or_else(|e| panic!("{name}: {e}")),
                    Outbound::Permission { params, .. } => {
                        let id = json!(next_id);
                        next_id += 1;
                        validator
                            .validate(
                                Direction::AgentToClient,
                                &crate::acp::jsonrpc::request(
                                    &id,
                                    "session/request_permission",
                                    params,
                                ),
                            )
                            .unwrap_or_else(|e| panic!("{name}: {e}"));
                        validator
                            .validate(Direction::ClientToAgent, &crate::acp::jsonrpc::result(&id, json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})))
                            .unwrap();
                    }
                    Outbound::Extension(_) => unreachable!("live mode queues extensions"),
                }
            }
        }
        // the queued extension events ride on the prompt response
        let response = prompt_response(
            &event(kind::TURN_END, 99, json!({"stop_reason": "finished"})),
            live.take_pending(),
        )
        .unwrap();
        validator
            .validate(
                Direction::ClientToAgent,
                &crate::acp::jsonrpc::request(
                    &json!(100),
                    "session/prompt",
                    json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "x"}]}),
                ),
            )
            .unwrap();
        validator
            .validate(
                Direction::AgentToClient,
                &crate::acp::jsonrpc::result(&json!(100), response),
            )
            .unwrap();
        // replay mode: every kind goes out as an update or `_ish/session_event`
        let mut replay = Mapper::replay(&[]);
        for name in kind::ALL {
            let out = replay.map(&event(
                name,
                1,
                json!({"request_id": "r", "tool_call_id": "c", "id": "c", "text": "t"}),
            ));
            assert!(!out.is_empty(), "{name} has a replay form");
            assert!(
                out.iter()
                    .all(|o| !matches!(o, Outbound::Permission { .. })),
                "replay never requests permission"
            );
        }
    }

    #[test]
    fn content_blocks_and_mcp_servers_parse() {
        let parts = parts_from_blocks(&json!([
            {"type": "text", "text": "hi"},
            {"type": "resource_link", "uri": "file:///a", "name": "a"},
            {"type": "resource", "resource": {"uri": "file:///b", "text": "body"}},
        ]))
        .unwrap();
        assert_eq!(parts.len(), 3);
        assert!(parts_from_blocks(&json!([{"type": "audio"}])).is_err());
        let servers = mcp_servers_from_acp(&json!([
            {"name": "a", "command": "x", "args": [], "env": []},
            {"type": "http", "name": "b", "url": "http://h", "headers": []},
        ]))
        .unwrap();
        assert_eq!(servers[0].transport, "stdio");
        assert_eq!(servers[1].transport, "http");
        assert!(mcp_servers_from_acp(&json!([{"name": "bad"}])).is_err());
    }
}

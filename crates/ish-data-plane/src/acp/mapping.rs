//! Core events ↔ ACP messages.
//!
//! Standard mapping (ACP's own messages): `token`/`thought` → `agent_message_chunk` /
//! `agent_thought_chunk` (a subagent's, which carry the `parent_tool_call_id` of the call that
//! runs it, → a `tool_call_update` of that call whose content is what the subagent has said so
//! far); `tool_start` → `tool_call`; `tool_update` / `tool_end` →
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
    /// The session's working folder: tool-call locations and diff paths the model wrote relative
    /// to it are sent absolute, as ACP requires.
    cwd: Option<std::path::PathBuf>,
    /// What each running subagent has said so far, by the tool call that runs it.
    children: std::collections::HashMap<String, ChildText>,
}

/// The most characters of a subagent's thinking, and of its text, a tool call shows while the
/// subagent runs: the end of it. Every update replaces the call's content, so this bounds what a
/// long answer costs to stream.
pub const CHILD_TEXT_SHOWN: usize = 4_000;

/// Once a subagent has said this many characters, its call's content is sent again only after
/// that many more: resending the end of the text with every small chunk would cost thousands of
/// times the text itself.
const CHILD_TEXT_STEP: usize = 1_000;

/// The end of what a subagent thought and said under one tool call.
#[derive(Debug, Default)]
struct ChildText {
    /// The text as it was before the model call in progress: what a retry of that call goes
    /// back to.
    before_call: (Tail, Tail),
    thought: Tail,
    text: Tail,
    /// Characters said so far, and how many of them the last content sent covered.
    said: usize,
    sent: usize,
    /// A retried attempt is still shown: the next content sent takes it away.
    stale: bool,
}

impl ChildText {
    /// The call's content as it is now, which the client then has.
    fn content(&mut self) -> Value {
        self.sent = self.said;
        self.stale = false;
        Value::Array(
            [self.thought.block(), self.text.block()]
                .into_iter()
                .flatten()
                .collect(),
        )
    }
}

/// The last [`CHILD_TEXT_SHOWN`] characters of a growing text.
#[derive(Debug, Default, Clone)]
struct Tail {
    text: String,
    cut: bool,
}

impl Tail {
    fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        let extra = self.text.chars().count().saturating_sub(CHILD_TEXT_SHOWN);
        if extra > 0 {
            let start = self
                .text
                .char_indices()
                .nth(extra)
                .map_or(self.text.len(), |(index, _)| index);
            self.text.drain(..start);
            self.cut = true;
        }
    }

    fn block(&self) -> Option<Value> {
        if self.text.is_empty() {
            return None;
        }
        let shown = if self.cut {
            format!("…{}", self.text)
        } else {
            self.text.clone()
        };
        Some(json!({"type": "content", "content": text_block(&shown)}))
    }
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
            ..Self::default()
        }
    }

    /// Go on with live events after a replay: what the replay learned about the calls still
    /// running is kept, so their next update continues where the replay ended.
    pub fn follow(mut self) -> Self {
        self.replay = false;
        self.outcomes.clear();
        self
    }

    /// Resolve relative tool-call paths against the session's working folder `cwd`.
    pub fn with_cwd(mut self, cwd: Option<&str>) -> Self {
        self.cwd = cwd.map(std::path::PathBuf::from);
        self
    }

    /// Map one event. May return nothing (queued) or one message, preceded by the content of a
    /// subagent's call when that subagent stops talking with some of it not yet sent.
    pub fn map(&mut self, event: &CoreEvent) -> Vec<Outbound> {
        let held = self.held_back(event);
        let mut out = self.map_event(event);
        if let Some(held) = held {
            out.insert(0, held);
        }
        out
    }

    /// The content still owed to the call of the subagent `event` comes from, if `event` ends
    /// its talking (anything but a chunk of its model call). It carries no `_meta`: it stands
    /// for no event of its own.
    fn held_back(&mut self, event: &CoreEvent) -> Option<Outbound> {
        if matches!(
            event.kind.as_str(),
            kind::TOKEN | kind::THOUGHT | kind::WARNING | kind::STREAM_RETRY
        ) {
            return None;
        }
        let parent = event.parent_tool_call_id.as_deref()?;
        let said = self.children.get_mut(parent)?;
        if !said.stale && said.said <= said.sent {
            return None;
        }
        Some(Outbound::Update(json!({
            "sessionId": event.session_id,
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": parent,
                "content": said.content(),
            },
        })))
    }

    fn map_event(&mut self, event: &CoreEvent) -> Vec<Outbound> {
        let session_id = &event.session_id;
        // A subagent's text is not the agent's own message: it is content of the tool call that
        // runs the subagent, never an `agent_message_chunk`.
        if let Some(said) = event
            .parent_tool_call_id
            .as_deref()
            .and_then(|parent| self.children.get_mut(parent))
        {
            match event.kind.as_str() {
                kind::STREAM_RETRY => {
                    (said.thought, said.text) = said.before_call.clone();
                    said.stale = true;
                }
                kind::TOKEN | kind::THOUGHT | kind::WARNING => {}
                // anything else it does ends the model call whose chunks came before
                _ => said.before_call = (said.thought.clone(), said.text.clone()),
            }
        }
        let child_update = match (event.kind.as_str(), event.parent_tool_call_id.as_deref()) {
            (kind::TOKEN | kind::THOUGHT, Some(parent)) => Some(self.child_update(parent, event)),
            _ => None,
        };
        if event.kind == kind::TOOL_END {
            // the call's result takes the place of what its subagent said while it ran
            if let Some(id) = event.payload_str("id") {
                self.children.remove(id);
            }
        }
        let cwd = self.cwd.as_deref();
        let standard = match event.kind.as_str() {
            _ if child_update.is_some() => child_update,
            kind::TOKEN => Some(chunk_update("agent_message_chunk", event)),
            kind::THOUGHT => Some(chunk_update("agent_thought_chunk", event)),
            kind::TOOL_START => Some(tool_call_update_for_start(event, cwd)),
            kind::TOOL_UPDATE => Some(tool_call_update(event, cwd, !self.replay)),
            kind::TOOL_END => Some(tool_call_update(event, cwd, false)),
            kind::PLAN => Some(plan_update(event)),
            kind::AVAILABLE_COMMANDS => Some(commands_update(event)),
            kind::MODE_CHANGED => Some(json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": event.payload_str("mode").unwrap_or("auto"),
            })),
            kind::TURN_START if self.replay => {
                // the prompt's text, then each of its images, as user message chunks
                let mut chunks = user_chunks_update(event).into_iter();
                let first = chunks.next();
                let mut out = Vec::new();
                if let Some(mut update) = first {
                    update["_meta"] = json!({"ish": {"event": event_meta(event, Value::Null)}});
                    out.push(Outbound::Update(
                        json!({"sessionId": session_id, "update": update}),
                    ));
                }
                out.extend(chunks.map(|update| {
                    Outbound::Update(json!({"sessionId": session_id, "update": update}))
                }));
                return out;
            }
            kind::PERMISSION_REQUESTED => {
                if self.replay {
                    return vec![Outbound::Update(self.replayed_permission(event))];
                }
                return vec![Outbound::Permission {
                    request_id: event.payload_str("request_id").unwrap_or("").to_string(),
                    params: permission_params(event, cwd),
                }];
            }
            _ => None,
        };
        match standard {
            Some(mut update) => {
                let mut ish = Map::new();
                let extra = with_paths_as_written(standard_extra(event), event, &update);
                ish.insert("event".into(), event_meta(event, extra));
                if event.kind == kind::TOOL_END {
                    // ACP has only `completed` and `failed`: how the call really ended
                    if let Some(status) = event.payload.get("status") {
                        ish.insert("outcome".into(), status.clone());
                    }
                }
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

    /// The update of tool call `parent` for a chunk its subagent produced: the call's content
    /// becomes what the subagent has thought and said so far (ACP replaces a call's content with
    /// each update), the end of it when it is long.
    fn child_update(&mut self, parent: &str, event: &CoreEvent) -> Value {
        let said = self.children.entry(parent.to_string()).or_default();
        let chunk = event.payload_str("text").unwrap_or("");
        if event.kind == kind::TOKEN {
            said.text.push(chunk);
        } else {
            said.thought.push(chunk);
        }
        said.said += chunk.chars().count();
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": parent,
        });
        // an update with no `content` member leaves the call showing what it shows
        if said.stale || said.said <= CHILD_TEXT_STEP || said.said - said.sent >= CHILD_TEXT_STEP {
            update["content"] = said.content();
        }
        update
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
        // a subagent's chunk is not the message's content: the chunk itself rides here
        kind::TOKEN | kind::THOUGHT if event.parent_tool_call_id.is_some() => {
            pick(&["attempt", "text"])
        }
        kind::TOKEN | kind::THOUGHT => pick(&["attempt"]),
        kind::TOOL_END => pick(&[
            "name",
            "kind",
            "raw_output_path",
            "duration_ms",
            "terminal_id",
            "signal",
        ]),
        kind::TOOL_UPDATE => pick(&["name", "terminal_id"]),
        kind::AVAILABLE_COMMANDS => Value::Null,
        _ => Value::Null,
    }
}

/// `extra` plus the paths of a tool call as the event has them, where the message carries them
/// differently (ACP wants absolute paths): `locations`, and `diff_path` (or the whole `diff` when
/// the message has none), so the exact event can still be rebuilt.
fn with_paths_as_written(extra: Value, event: &CoreEvent, update: &Value) -> Value {
    if !matches!(
        event.kind.as_str(),
        kind::TOOL_START | kind::TOOL_UPDATE | kind::TOOL_END
    ) {
        return extra;
    }
    let mut out = match extra {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let payload = &event.payload;
    if let Some(locations) = payload.get("locations") {
        if update.get("locations") != Some(locations) {
            out.insert("locations".into(), locations.clone());
        }
    }
    if let Some(diff) = payload.get("diff").filter(|d| d.is_object()) {
        let sent = update
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find(|i| i["type"] == "diff"));
        match sent {
            Some(sent) if sent.get("path") == diff.get("path") => {}
            Some(_) => {
                out.insert(
                    "diff_path".into(),
                    diff.get("path").cloned().unwrap_or(Value::Null),
                );
            }
            None => {
                out.insert("diff".into(), diff.clone());
            }
        }
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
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

/// The prompt of a `turn_start` as `user_message_chunk` updates: its text, then one per image.
fn user_chunks_update(event: &CoreEvent) -> Vec<Value> {
    let parts: Vec<&Value> = event
        .payload
        .get("prompt")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let text = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    let images: Vec<Value> = parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
        .map(|part| {
            json!({"type": "image",
                   "data": part.get("data").cloned().unwrap_or(json!("")),
                   "mimeType": part.get("media_type").cloned().unwrap_or(json!(""))})
        })
        .collect();
    let mut chunks = Vec::new();
    if !text.is_empty() || images.is_empty() {
        chunks.push(json!({"sessionUpdate": "user_message_chunk", "content": text_block(&text)}));
    }
    chunks.extend(
        images
            .into_iter()
            .map(|image| json!({"sessionUpdate": "user_message_chunk", "content": image})),
    );
    chunks
}

/// `path` as ACP wants it: absolute (a relative path joined to `cwd`), with `.` and `..` folded.
/// `None` for a path that cannot be made absolute or is not a usable path.
fn absolute_path(path: &str, cwd: Option<&std::path::Path>) -> Option<String> {
    use std::path::{Component, Path, PathBuf};
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let path = Path::new(path);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.filter(|c| c.is_absolute())?.join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.is_absolute()
        .then(|| out.to_string_lossy().into_owned())
}

/// The payload's locations with absolute paths; a location whose path cannot be made absolute is
/// left out.
fn locations_json(payload: &Value, cwd: Option<&std::path::Path>) -> Value {
    let locations = payload
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|location| {
            let path = absolute_path(location.get("path")?.as_str()?, cwd)?;
            let mut location = location.clone();
            location["path"] = json!(path);
            Some(location)
        })
        .collect();
    Value::Array(locations)
}

fn tool_call_update_for_start(event: &CoreEvent, cwd: Option<&std::path::Path>) -> Value {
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
        "locations": locations_json(p, cwd),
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

/// `terminal`: the client that gets this update has the call's terminal and has not been asked to
/// release it (a live update of a running call). At the call's end the terminal is released, and
/// in a replay the client may never have had it: then the call shows its result as text.
fn tool_call_update(event: &CoreEvent, cwd: Option<&std::path::Path>, terminal: bool) -> Value {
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
    if let Some(terminal) = p
        .get("terminal_id")
        .and_then(Value::as_str)
        .filter(|_| terminal)
    {
        content.push(json!({"type": "terminal", "terminalId": terminal}));
    }
    let diff = p.get("diff").filter(|d| d.is_object()).and_then(|diff| {
        let path = absolute_path(diff.get("path")?.as_str()?, cwd)?;
        Some((diff, path))
    });
    if let Some((diff, path)) = diff {
        let mut item = json!({
            "type": "diff",
            "path": path,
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
        "locations": locations_json(p, cwd),
    });
    // an update with nothing to show leaves the call's content as it is (a `content` member,
    // also an empty one, replaces it)
    if !content.is_empty() {
        update["content"] = Value::Array(content);
    }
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

fn permission_params(event: &CoreEvent, cwd: Option<&std::path::Path>) -> Value {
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
            "locations": locations_json(p, cwd),
        },
        "options": options,
        "_meta": {"ish": {"event": event_meta(event, json!({"request_id": p.get("request_id")}))}},
    })
}

/// The `session/prompt` response for a turn that ended with `turn_end` (`None` when the stop
/// reason maps to a JSON-RPC error: see [`StopReason::acp`]). `ext` holds the turn's extension events
/// that no update carried: `_meta.ish.ext` of the response, or `ext` in the error's details.
pub fn prompt_response(turn_end: &CoreEvent, ext: Vec<Value>) -> Result<Value, UiError> {
    let reason_text = turn_end.payload_str("stop_reason").unwrap_or("end_turn");
    let reason = StopReason::parse(reason_text).unwrap_or(StopReason::EndTurn);
    let code = match reason.acp() {
        Ok(stop) => {
            let mut ish = json!({"stop_reason": reason.as_str(), "event": turn_end.to_json()});
            if !ext.is_empty() {
                ish["ext"] = Value::Array(ext);
            }
            return Ok(json!({"stopReason": stop, "_meta": {"ish": ish}}));
        }
        Err(code) => code,
    };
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
    // The turn's own error says what failed; the stop reason only that it did.
    let error = &turn_end.payload["error"];
    let own = error["code"].as_str().and_then(UiErrorCode::parse);
    // Another code's details are not this code's: a code no client knows stays in `event`.
    let mut details = match own {
        Some(_) => error["details"].as_object().cloned().unwrap_or_default(),
        None if code == UiErrorCode::Interrupted => Map::new(),
        None => Map::from_iter([("message".to_string(), json!(message))]),
    };
    let code = own.unwrap_or(code);
    details.insert("stop_reason".into(), json!(reason.as_str()));
    details.insert("event".into(), turn_end.to_json());
    if !ext.is_empty() {
        details.insert("ext".into(), Value::Array(ext));
    }
    Err(UiError::new(code, message).with_details(Value::Object(details)))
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
    let ish = update
        .get("_meta")
        .or_else(|| params.get("_meta"))?
        .get("ish")?;
    let meta = ish.get("event")?;
    let extra = meta.get("extra").cloned().unwrap_or(Value::Null);
    let extra_get = |key: &str| extra.get(key).cloned();
    let kind = meta.get("kind")?.as_str()?.to_string();
    let mut payload = Map::new();
    match kind.as_str() {
        kind::TOKEN | kind::THOUGHT => {
            payload.insert(
                "text".into(),
                extra_get("text")
                    .or_else(|| update.pointer("/content/text").cloned())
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
                extra_get("locations")
                    .or_else(|| update.get("locations").cloned())
                    .unwrap_or(json!([])),
            );
        }
        kind::TOOL_UPDATE | kind::TOOL_END => {
            payload.insert("id".into(), update.get("toolCallId")?.clone());
            if let Some(extra) = extra.as_object() {
                for (key, value) in extra.iter().filter(|(key, _)| *key != "diff_path") {
                    payload.insert(key.clone(), value.clone());
                }
            }
            if let Some(kind) = update.get("kind") {
                payload.insert("kind".into(), kind.clone());
            }
            if let Some(status) = ish.get("outcome").or_else(|| update.get("status")) {
                payload.insert("status".into(), status.clone());
            }
            if !payload.contains_key("locations") {
                payload.insert(
                    "locations".into(),
                    update.get("locations").cloned().unwrap_or(json!([])),
                );
            }
            if let Some(raw) = update.get("rawOutput") {
                payload.insert("result".into(), raw.clone());
            }
            if let Some(diff) = update
                .get("content")
                .and_then(Value::as_array)
                .and_then(|items| items.iter().find(|i| i.get("type") == Some(&json!("diff"))))
            {
                // the path as the event has it, when the message carries it absolute
                let path = extra_get("diff_path").or_else(|| diff.get("path").cloned());
                payload.insert(
                    "diff".into(),
                    json!({
                        "path": path,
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
            // an image is checked by the session, with every other surface's prompt images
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
                timeout: None,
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
                timeout: None,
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
/// selects and `bool` options booleans. A free-text `string` option (an SDK agent's `model`) is a
/// select of its suggested values and always its current one, marked `_meta.ish.freeText`:
/// `session/set_config_option` takes any other text for it too.
pub fn config_options_acp(options: &[ConfigOption]) -> Value {
    let mut out = Vec::new();
    for option in options {
        let mut entry = json!({
            "id": option.key,
            "name": option.name,
            "description": option.description,
            "currentValue": option.value,
        });
        match option.value_type.as_str() {
            "bool" => entry["type"] = json!("boolean"),
            kind @ ("enum" | "string") => {
                let mut values: Vec<&Value> = option.allowed_values.iter().collect();
                if kind == "string" {
                    // unset (no text): there is no value to show as chosen
                    if option.value.as_str().is_none_or(str::is_empty) {
                        continue;
                    }
                    if !values.contains(&&option.value) {
                        values.insert(0, &option.value);
                    }
                    entry["_meta"] = json!({"ish": {"freeText": true}});
                }
                entry["type"] = json!("select");
                entry["options"] = values
                    .into_iter()
                    .map(|v| {
                        let text = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                        json!({"value": text, "name": text})
                    })
                    .collect();
            }
            _ => continue,
        }
        if let Some(category) = &option.category {
            entry["category"] = json!(category);
        }
        out.push(entry);
    }
    Value::Array(out)
}

/// A `terminal` auth method: the client runs the agent's own command line with `args` appended,
/// in a terminal the person types into.
#[derive(Clone, Debug)]
pub struct TerminalAuth {
    pub id: String,
    pub name: String,
    pub description: String,
    pub args: Vec<String>,
}

/// `initialize` result. `auth_env_names` lists one method per credential variable (id
/// `env_var:NAME`, the protocol's `agent` kind: `authenticate` checks that the variable is set),
/// after `terminal` (given only for a client that runs terminal sign-ins). `account` advertises
/// `auth/status` and `logout`.
pub fn initialize_result(
    agent_name: &str,
    agent_version: &str,
    auth_env_names: &[String],
    terminal: Option<&TerminalAuth>,
    account: bool,
) -> Value {
    let mut auth_methods: Vec<Value> = terminal
        .map(|auth| {
            json!({
                "id": auth.id,
                "name": auth.name,
                "description": auth.description,
                "type": "terminal",
                "args": auth.args,
                "env": {},
            })
        })
        .into_iter()
        .collect();
    let env_methods = auth_env_names.iter().map(|name| {
        json!({
            "id": format!("env_var:{name}"),
            "name": format!("Set {name}"),
            "description": format!("Set the {name} environment variable for the agent process."),
            "_meta": {"ish": {"env": [name]}},
        })
    });
    auth_methods.extend(env_methods);
    let mut result = json!({
        "protocolVersion": super::PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "mcpCapabilities": {"http": true, "sse": false},
            "sessionCapabilities": {"close": {}, "delete": {}, "list": {}},
        },
        "authMethods": auth_methods,
        "agentInfo": {"name": agent_name, "title": agent_name, "version": agent_version},
    });
    if account {
        result["agentCapabilities"]["auth"] = json!({"status": {}, "logout": {}});
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
    fn a_free_text_option_is_a_select_with_its_current_value() {
        let option = |key: &str, value: Value, allowed: Vec<Value>| ConfigOption {
            key: key.into(),
            name: key.into(),
            description: String::new(),
            value_type: "string".into(),
            value,
            allowed_values: allowed,
            category: Some("thought_level".into()),
        };
        let shown = config_options_acp(&[
            option("model", json!("b"), vec![json!("a"), json!("b")]),
            option("effort", json!("mine"), vec![json!("a")]),
            option("unset", json!(""), vec![json!("a")]),
            option("null", Value::Null, vec![]),
        ]);
        let shown = shown.as_array().unwrap();
        assert_eq!(shown.len(), 2, "{shown:?}");
        let values = |entry: &Value| -> Vec<Value> {
            let options = entry["options"].as_array().unwrap();
            options.iter().map(|o| o["value"].clone()).collect()
        };
        assert_eq!(values(&shown[0]), ["a", "b"]);
        assert_eq!(values(&shown[1]), ["mine", "a"]);
        for entry in shown {
            assert_eq!(entry["type"], "select");
            assert_eq!(entry["category"], "thought_level");
            assert_eq!(entry["_meta"]["ish"]["freeText"], true);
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

    /// The message carries absolute paths (the model's, resolved against the session's folder);
    /// a path that cannot be made absolute is left out; the event still rebuilds as written.
    #[test]
    fn tool_call_paths_are_absolute_in_the_message_and_rebuild_as_written() {
        let cwd = std::env::temp_dir().join("ish-ws");
        let absolute = |relative: &str| {
            let mut path = cwd.clone();
            path.extend(relative.split('/'));
            path.to_string_lossy().into_owned()
        };
        let start = event(
            kind::TOOL_START,
            1,
            json!({"id": "c1", "name": "edit", "kind": "edit", "title": "edit src/./x/../a.rs",
                   "arguments": {"path": "src/./x/../a.rs"},
                   "locations": [{"path": "src/./x/../a.rs", "line": 3}]}),
        );
        let end = event(
            kind::TOOL_END,
            2,
            json!({"id": "c1", "name": "edit", "status": "completed", "result": "ok",
                   "kind": "edit", "locations": [{"path": "src/./x/../a.rs", "line": 3}],
                   "diff": {"path": "../ish-ws/src/a.rs", "old_text": "a", "new_text": "b"}}),
        );
        let mut mapper = Mapper::live().with_cwd(Some(&cwd.to_string_lossy()));
        for original in [&start, &end] {
            let Outbound::Update(params) = &mapper.map(original)[0] else {
                panic!("expected update")
            };
            let update = &params["update"];
            assert_eq!(
                update["locations"],
                json!([{"path": absolute("src/a.rs"), "line": 3}]),
                "{update}"
            );
            if original.kind == kind::TOOL_END {
                assert_eq!(update["content"][0]["type"], "diff", "{update}");
                assert_eq!(update["content"][0]["path"], absolute("src/a.rs").as_str());
            }
            assert_eq!(update_to_core(params).unwrap().payload, original.payload);
        }
        // with no folder to resolve against, a relative path has no absolute form
        let mut mapper = Mapper::live();
        for original in [&start, &end] {
            let Outbound::Update(params) = &mapper.map(original)[0] else {
                panic!("expected update")
            };
            let update = &params["update"];
            assert_eq!(update["locations"], json!([]), "{update}");
            assert!(
                !update["content"].to_string().contains("\"diff\""),
                "{update}"
            );
            assert_eq!(update_to_core(params).unwrap().payload, original.payload);
        }
    }

    fn child(kind: &str, sequence: u64, parent: &str, text: &str) -> CoreEvent {
        CoreEvent {
            parent_tool_call_id: Some(parent.into()),
            child_sequence: Some(sequence),
            ..event(kind, sequence, json!({"text": text, "attempt": 1}))
        }
    }

    fn update_of(mapper: &mut Mapper, event: &CoreEvent) -> Value {
        let out = mapper.map(event);
        assert_eq!(out.len(), 1, "{out:?}");
        let Outbound::Update(params) = &out[0] else {
            panic!("expected an update: {out:?}")
        };
        assert_eq!(update_to_core(params).as_ref(), Some(event));
        params["update"].clone()
    }

    fn shown(update: &Value) -> Vec<String> {
        update["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                assert_eq!(item["type"], "content", "{update}");
                item["content"]["text"].as_str().unwrap().to_string()
            })
            .collect()
    }

    /// A subagent's chunks update the tool call that runs it: what it thought and said so far,
    /// each subagent under its own call, and nothing as the agent's own message.
    #[test]
    fn a_subagents_chunks_are_content_of_the_tool_call_that_runs_it() {
        for mut mapper in [Mapper::live(), Mapper::replay(&[])] {
            let mut last = HashMap::new();
            for (sequence, (kind, parent, text)) in [
                (kind::THOUGHT, "a", "hm"),
                (kind::TOKEN, "a", "one "),
                (kind::TOKEN, "b", "uno "),
                (kind::TOKEN, "a", "two"),
                (kind::TOKEN, "b", "dos"),
            ]
            .into_iter()
            .enumerate()
            {
                let update = update_of(&mut mapper, &child(kind, sequence as u64, parent, text));
                assert_eq!(update["sessionUpdate"], "tool_call_update", "{update}");
                assert_eq!(update["toolCallId"], parent, "{update}");
                assert!(update.get("status").is_none(), "{update}");
                last.insert(parent, shown(&update));
            }
            assert_eq!(last["a"], ["hm", "one two"]);
            assert_eq!(last["b"], ["uno dos"]);
            // the call's end shows its result alone, and a later run under the same id starts empty
            let end = event(
                kind::TOOL_END,
                9,
                json!({"id": "a", "name": "task", "status": "completed", "kind": "other",
                       "locations": [], "result": "the answer"}),
            );
            assert_eq!(shown(&update_of(&mut mapper, &end)), ["the answer"]);
            let again = update_of(&mut mapper, &child(kind::TOKEN, 10, "a", "new"));
            assert_eq!(shown(&again), ["new"]);
        }
    }

    /// Every chunk is an update (it carries the event), but a long stream does not resend the
    /// call's content with each one.
    #[test]
    fn a_long_stream_of_small_chunks_costs_a_bounded_multiple_of_its_text() {
        let mut mapper = Mapper::live();
        let (mut said, mut sent) = (0, 0);
        for sequence in 0..20_000 {
            let update = update_of(&mut mapper, &child(kind::TOKEN, sequence, "a", "word"));
            said += 4;
            if update.get("content").is_some() {
                sent += shown(&update)[0].len();
            }
        }
        assert!(sent < 8 * said, "{sent} bytes of content for {said} said");
    }

    /// A long answer is shown by its end, so one update never carries more than that.
    #[test]
    fn a_long_subagent_text_is_shown_by_its_end() {
        let mut mapper = Mapper::live();
        let chunk = "é".repeat(1_000);
        let mut update = Value::Null;
        for sequence in 0..6 {
            update = update_of(&mut mapper, &child(kind::TOKEN, sequence, "a", &chunk));
        }
        let text = &shown(&update)[0];
        assert_eq!(text.chars().count(), CHILD_TEXT_SHOWN + 1);
        assert!(text.starts_with("…é"), "{}", &text[..8]);
    }

    /// A delegated command's terminal and signal come back from the update, also where the
    /// message itself names no terminal (the call's end, and a replay).
    #[test]
    fn a_tool_events_terminal_and_signal_survive_the_round_trip() {
        for mut mapper in [Mapper::live(), Mapper::replay(&[])] {
            for original in [
                event(
                    kind::TOOL_UPDATE,
                    1,
                    json!({"id": "b", "status": "in_progress", "locations": [], "terminal_id": "t1"}),
                ),
                event(
                    kind::TOOL_END,
                    2,
                    json!({"id": "b", "name": "bash", "status": "failed", "kind": "execute",
                           "locations": [], "result": "partial", "terminal_id": "t1",
                           "signal": "SIGKILL"}),
                ),
            ] {
                let out = mapper.map(&original);
                let Outbound::Update(params) = &out[0] else {
                    panic!("expected an update: {out:?}")
                };
                assert_eq!(update_to_core(params).unwrap().payload, original.payload);
            }
        }
    }

    /// A subagent's retried model call replaces what that call had streamed, in the call's
    /// content too; what it said before, and another subagent's text, stay.
    #[test]
    fn a_subagents_retry_drops_the_retried_attempt_from_the_calls_content() {
        let mut mapper = Mapper::live();
        let mut sequence = 0;
        let mut feed = |mapper: &mut Mapper, kind: &str, parent: &str, text: &str| {
            sequence += 1;
            mapper.map(&child(kind, sequence, parent, text))
        };
        feed(&mut mapper, kind::TOKEN, "a", "kept ");
        feed(&mut mapper, kind::USAGE, "a", "");
        feed(&mut mapper, kind::TOKEN, "a", "lost");
        feed(&mut mapper, kind::TOKEN, "b", "other");
        feed(&mut mapper, kind::STREAM_RETRY, "a", "");
        let out = feed(&mut mapper, kind::TOKEN, "a", "again");
        let Outbound::Update(params) = &out[0] else {
            panic!("expected an update: {out:?}")
        };
        assert_eq!(shown(&params["update"]), ["kept again"]);
        let out = feed(&mut mapper, kind::TOKEN, "b", "!");
        let Outbound::Update(params) = &out[0] else {
            panic!("expected an update: {out:?}")
        };
        assert_eq!(shown(&params["update"]), ["other!"]);
    }

    /// A subagent that starts a tool shows everything it said before it: the end that was held
    /// back is sent with the event that ends the model call.
    #[test]
    fn a_subagents_held_back_text_is_shown_when_it_starts_a_tool() {
        let mut mapper = Mapper::live();
        let said = "x".repeat(1_500);
        for (sequence, piece) in [&said[..1_000], &said[1_000..]].into_iter().enumerate() {
            mapper.map(&child(kind::TOKEN, sequence as u64 + 1, "a", piece));
        }
        let start = CoreEvent {
            parent_tool_call_id: Some("a".into()),
            child_sequence: Some(3),
            ..event(
                kind::TOOL_START,
                3,
                json!({"id": "a:1", "name": "bash", "arguments": {}}),
            )
        };
        let out = mapper.map(&start);
        assert_eq!(out.len(), 2, "{out:?}");
        let Outbound::Update(params) = &out[0] else {
            panic!("expected an update: {out:?}")
        };
        assert_eq!(params["update"]["toolCallId"], "a");
        assert_eq!(shown(&params["update"]), [said.as_str()]);
        // the added update is no event of its own
        assert_eq!(update_to_core(params), None);
        // nothing is held back any more
        assert_eq!(mapper.map(&child(kind::USAGE, 4, "a", "")).len(), 0);
    }

    #[test]
    fn a_retried_subagent_attempt_leaves_the_screen_with_the_next_chunk() {
        let mut mapper = Mapper::live();
        mapper.map(&child(kind::TOKEN, 1, "a", &"l".repeat(5_000)));
        mapper.map(&child(kind::STREAM_RETRY, 2, "a", ""));
        let out = mapper.map(&child(kind::TOKEN, 3, "a", "again"));
        let Outbound::Update(params) = &out[0] else {
            panic!("expected an update: {out:?}")
        };
        assert_eq!(shown(&params["update"]), ["again"]);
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
    fn how_a_call_ended_is_the_updates_outcome() {
        for (status, shown) in [
            ("completed", "completed"),
            ("failed", "failed"),
            ("cancelled", "failed"),
            ("interrupted", "failed"),
        ] {
            let end = event(
                kind::TOOL_END,
                1,
                json!({"id": "c", "name": "bash", "status": status, "kind": "execute",
                       "locations": [], "result": "x"}),
            );
            let Outbound::Update(params) = &Mapper::live().map(&end)[0] else {
                panic!()
            };
            let update = &params["update"];
            assert_eq!(update["status"], shown);
            assert_eq!(update["_meta"]["ish"]["outcome"], status);
            assert!(update["_meta"]["ish"]["event"]["extra"]["status"].is_null());
            assert_eq!(update_to_core(params), Some(end));
        }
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
        // The turn's extension events ride along, in an answer and in an error alike.
        let ext = vec![event(kind::TURN_START, 1, json!({})).to_json()];
        assert!(ok["_meta"]["ish"].get("ext").is_none());
        let ok = prompt_response(&end("max_turns"), ext.clone()).unwrap();
        assert_eq!(ok["_meta"]["ish"]["ext"], json!(ext));
        for reason in ["error", "interrupted", "context_overflow"] {
            let without = prompt_response(&end(reason), vec![]).unwrap_err();
            assert!(without.details.get("ext").is_none(), "{reason}");
            let with = prompt_response(&end(reason), ext.clone()).unwrap_err();
            assert_eq!(with.details["ext"], json!(ext), "{reason}");
            assert_eq!(with.details["event"]["kind"], "turn_end", "{reason}");
        }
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
                json!({"kind": "summary", "messages_before": 9, "messages_after": 3, "removed_messages": 7,
                       "kept_messages": 1, "summary_calls": 1, "context_used_before": 10, "context_used": 2,
                       "archive_id": "a", "summary": "s"}),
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
                json!({"stop_reason": "end_turn", "result": {}}),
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
            &event(kind::TURN_END, 99, json!({"stop_reason": "end_turn"})),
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

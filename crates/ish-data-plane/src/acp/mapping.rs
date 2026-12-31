//! Core events ↔ ACP messages.
//!
//! Standard mapping (ACP's own messages): `token`/`thought` → `agent_message_chunk` /
//! `agent_thought_chunk` (a subagent's, which carry the `parent_tool_call_id` of the call that
//! runs it, → a `tool_call_update` of that call whose content is what the subagent has said so
//! far); `tool_start` → `tool_call`; `tool_update` / `tool_end` →
//! `tool_call_update`; `plan` → `plan`; `available_commands` → `available_commands_update`;
//! `mode_changed` → `current_mode_update`; `permission_requested` → the agent-to-client request
//! `session/request_permission`; `question_requested` → `elicitation/create`; `plan_presented` →
//! `session/request_permission`; `session_info_changed` → `session_info_update`; `usage` with both
//! numbers of the context → `usage_update`; `turn_end` → the `session/prompt` response. For a client
//! that says it has them ([`ClientCaps`]): `compaction_started` / `compaction` → `compaction_update`,
//! `warning`, a wait before a retry and an unenforced `sandbox_state` → `notice`, a subagent → a session of its own.
//!
//! Every other core event travels in `_meta.ish` attached to a standard update during a turn, or as
//! the `_ish/session_event` notification between turns (and for a wait before a retry, during which
//! nothing else is sent). Every standard message also carries
//! `_meta.ish.event` (id, sequence, kind and the payload members ACP cannot hold), so a client can
//! rebuild the exact core event; a client that ignores `_meta` loses only that.

use super::client::{plan_params, plan_text_update, question_params, ClientCaps};
use crate::events::{
    kind, rfc3339, ConfigOption, ContentPart, CoreEvent, McpServerSpec, Mode, NameValue,
    SandboxLimit, StopReason, UiError, UiErrorCode,
};
use serde_json::{json, Map, Value};

/// One ACP message ish sends for a core event.
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// `session/update` params (`{sessionId, update}`).
    Update(Value),
    /// `session/request_permission` params, plus the core request id it answers.
    Permission { request_id: String, params: Value },
    /// `elicitation/create` params, plus the core request id it answers.
    Question { request_id: String, params: Value },
    /// `session/request_permission` params for a plan, plus the core request id it answers.
    Plan { request_id: String, params: Value },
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
    names: ClientNames,
    /// What each running subagent has said so far, by the tool call that runs it.
    children: std::collections::HashMap<String, ChildText>,
    client: ClientCaps,
    /// The title of each running call, for the subagent it may start.
    titles: std::collections::HashMap<String, String>,
    /// The calls whose subagent the client was shown as a session.
    child_sessions: std::collections::HashSet<String>,
    /// The end of what each running command has written.
    outputs: std::collections::HashMap<String, LiveOutput>,
}

/// The events whose last one says how the session is now: its commands, title, usage, task list and
/// presented plan.
pub const STATE_KINDS: [&str; 5] = [
    kind::AVAILABLE_COMMANDS,
    kind::SESSION_INFO_CHANGED,
    kind::USAGE,
    kind::PLAN,
    kind::PLAN_PRESENTED,
];

/// The most bytes of a running command's output its call shows: the end of it.
pub const OUTPUT_SHOWN: usize = 32 * 1024;

#[derive(Debug, Default)]
struct LiveOutput {
    text: String,
    /// The offset the next part should have.
    next: u64,
}

impl LiveOutput {
    fn push(&mut self, offset: u64, part: &str) {
        if offset > self.next {
            self.text.push_str("\n…\n");
        }
        self.next = offset + part.len() as u64;
        self.text.push_str(part);
        let mut cut = self.text.len().saturating_sub(OUTPUT_SHOWN);
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
    }
}

/// The id under which a client that shows subagents sees the one that call `call_id` runs. It is as
/// safe in a file name as a session id.
pub fn child_session_id(session_id: &str, call_id: &str) -> String {
    let call: String = call_id
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' => c,
            _ => '_',
        })
        .collect();
    format!("{session_id}_{call}")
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

    pub fn for_client(mut self, client: ClientCaps) -> Self {
        self.client = client;
        self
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
        self.names.cwd = cwd.map(std::path::PathBuf::from);
        self
    }

    /// The session's files are in a sandbox, where paths are POSIX paths. `folders`: each folder there that is one of the
    /// client's, by its name there and the client's own. ACP names files as the client does.
    pub fn in_sandbox(mut self, folders: Option<Vec<(String, String)>>) -> Self {
        self.names.sandbox = folders;
        self
    }

    /// Map one event. May return nothing (queued) or one message, preceded by the content of a
    /// subagent's call when that subagent stops talking with some of it not yet sent.
    pub fn map(&mut self, event: &CoreEvent) -> Vec<Outbound> {
        let mut out: Vec<Outbound> = self.held_back(event).into_iter().collect();
        out.extend(self.child_begins(event));
        out.extend(self.map_event(event));
        out.extend(self.child_ends(event));
        out
    }

    /// A turn the client did not start with `session/prompt`: its prompt as user message chunks.
    pub fn announce(&mut self, event: &CoreEvent) -> Vec<Outbound> {
        let mut chunks = user_chunks_update(event);
        if let Some(first) = chunks.first_mut() {
            let extra = pick(
                &event.payload,
                &["turn_id", "source", "message_id", "command"],
            );
            let mut ish = Map::new();
            ish.insert("event".into(), event_meta(event, extra));
            if !self.replay && !self.pending_ext.is_empty() {
                ish.insert("ext".into(), Value::Array(self.take_pending()));
            }
            first["_meta"] = json!({"ish": ish});
        }
        chunks
            .into_iter()
            .map(|update| {
                Outbound::Update(json!({"sessionId": event.session_id, "update": update}))
            })
            .collect()
    }

    /// The state of the subagent that call `call_id` runs, for a client that shows subagents.
    fn child_state(&self, event: &CoreEvent, call_id: &str, state: Value) -> Outbound {
        Outbound::Update(json!({
            "sessionId": event.session_id,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": child_session_id(&event.session_id, call_id),
                "title": self.titles.get(call_id),
                "capabilities": {},
                "state": state,
            },
        }))
    }

    fn child_begins(&mut self, event: &CoreEvent) -> Option<Outbound> {
        if event.kind == kind::TOOL_START {
            if let (Some(id), Some(title)) = (event.payload_str("id"), event.payload_str("title")) {
                self.titles.insert(id.to_string(), title.to_string());
            }
        }
        let parent = event
            .parent_tool_call_id
            .as_deref()
            .filter(|_| self.client.subagents)?;
        let first = self.child_sessions.insert(parent.to_string());
        let state = match event.kind.as_str() {
            kind::PERMISSION_REQUESTED => "requires_action",
            kind::PERMISSION_RESOLVED => "running",
            _ if first => "running",
            _ => return None,
        };
        Some(self.child_state(event, parent, json!({"state": state})))
    }

    fn child_ends(&mut self, event: &CoreEvent) -> Option<Outbound> {
        if event.kind != kind::TOOL_END {
            return None;
        }
        let id = event.payload_str("id")?;
        let ended = self.child_sessions.remove(id).then(|| {
            let reason = match event.payload_str("status") {
                Some("cancelled" | "interrupted") => "cancelled",
                Some("failed") => "error",
                _ => "end_turn",
            };
            self.child_state(event, id, json!({"state": "idle", "stopReason": reason}))
        });
        self.titles.remove(id);
        ended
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
        let of_child = event
            .parent_tool_call_id
            .as_deref()
            .filter(|_| self.client.subagents)
            .map(|parent| child_session_id(&event.session_id, parent));
        let session_id = of_child.as_ref().unwrap_or(&event.session_id);
        let own = event.parent_tool_call_id.is_none() || of_child.is_some();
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
            (kind::TOKEN | kind::THOUGHT, Some(parent)) if of_child.is_none() => {
                Some(self.child_update(parent, event))
            }
            _ => None,
        };
        if event.kind == kind::TOOL_END {
            // the call's result takes the place of what its subagent said while it ran
            if let Some(id) = event.payload_str("id") {
                self.children.remove(id);
                self.outputs.remove(id);
            }
        }
        let output = self.live_output(event);
        let waits = (!self.replay).then(|| retry_wait(event)).flatten();
        let names = &self.names;
        let standard = match event.kind.as_str() {
            _ if child_update.is_some() => child_update,
            kind::TOKEN => Some(chunk_update("agent_message_chunk", event)),
            kind::THOUGHT => Some(chunk_update("agent_thought_chunk", event)),
            kind::TOOL_START => Some(tool_call_update_for_start(event, names)),
            kind::TOOL_UPDATE => {
                let mut update = tool_call_update(event, names, !self.replay);
                if let Some(output) = output {
                    update["content"] = output;
                }
                Some(update)
            }
            kind::TOOL_END => Some(tool_call_update(event, names, false)),
            kind::PLAN => Some(plan_update(event)),
            kind::AVAILABLE_COMMANDS => Some(commands_update(event)),
            kind::MODE_CHANGED => Some(json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": event.payload_str("mode").unwrap_or("auto"),
            })),
            // a client without subagents has the answer in the tool call that ran the run
            kind::SUBAGENT if !self.client.subagents => return Vec::new(),
            kind::TURN_START if self.replay => return self.announce(event),
            kind::PERMISSION_REQUESTED => {
                if self.replay {
                    return vec![Outbound::Update(self.replayed_permission(event))];
                }
                return vec![Outbound::Permission {
                    request_id: event.payload_str("request_id").unwrap_or("").to_string(),
                    params: permission_params(event, names),
                }];
            }
            kind::QUESTION_REQUESTED if !self.replay && self.client.elicitation_form => {
                return vec![Outbound::Question {
                    request_id: event.payload_str("request_id").unwrap_or("").to_string(),
                    params: question_params(event, event_meta(event, whole(event))),
                }];
            }
            kind::PLAN_PRESENTED => {
                let mut out = Vec::new();
                if self.client.plan {
                    let text = event.payload_str("text").unwrap_or("");
                    out.push(self.update(event, session_id, plan_text_update(session_id, text)));
                } else if self.replay {
                    return vec![extension(event)];
                }
                if !self.replay {
                    out.push(Outbound::Plan {
                        request_id: event.payload_str("request_id").unwrap_or("").to_string(),
                        params: plan_params(event, event_meta(event, whole(event))),
                    });
                }
                return out;
            }
            kind::SESSION_INFO_CHANGED => Some(json!({
                "sessionUpdate": "session_info_update",
                "title": event.payload.get("title"),
                "updatedAt": rfc3339(event.time_ms),
            })),
            kind::USAGE if event.parent_tool_call_id.is_none() => usage_update(&event.payload),
            kind::COMPACTION_STARTED | kind::COMPACTION if own && self.client.compaction => {
                Some(compaction_update(event))
            }
            kind::WARNING if own && self.client.notices => {
                let message = event.payload_str("message").filter(|m| !m.is_empty());
                let title = message.or(event.payload_str("code")).unwrap_or("warning");
                Some(notice(title))
            }
            kind::STREAM_RETRY if own && self.client.notices => waits.as_deref().map(notice),
            kind::SANDBOX_STATE if self.client.notices => {
                sandbox_warning(&event.payload).map(|title| notice(&title))
            }
            _ => None,
        };
        match standard {
            Some(update) => vec![self.update(event, session_id, update)],
            None => {
                if self.replay {
                    vec![extension(event)]
                } else if waits.is_some() {
                    // no update comes while the call waits: now, after the events that wait
                    let session_id = &event.session_id;
                    let before = self.take_pending().into_iter().map(|event| {
                        Outbound::Extension(json!({"sessionId": session_id, "event": event}))
                    });
                    before.chain([extension(event)]).collect()
                } else {
                    self.pending_ext.push(event.to_json());
                    Vec::new()
                }
            }
        }
    }

    /// `update` as the message for `event`: with what the event has beyond it and the extension
    /// events that wait.
    fn update(&mut self, event: &CoreEvent, session_id: &str, mut update: Value) -> Outbound {
        let mut ish = Map::new();
        let extra = with_paths_as_written(standard_extra(event), event, &update);
        let mut meta = event_meta(event, extra);
        if session_id != event.session_id {
            meta["session_id"] = json!(event.session_id);
        }
        ish.insert("event".into(), meta);
        if event.kind == kind::TOOL_END {
            // ACP has only `completed` and `failed`: how the call really ended
            if let Some(status) = event.payload.get("status") {
                ish.insert("outcome".into(), status.clone());
            }
        }
        if !self.pending_ext.is_empty() {
            ish.insert("ext".into(), Value::Array(self.take_pending()));
        }
        update["_meta"] = json!({"ish": ish});
        Outbound::Update(json!({"sessionId": session_id, "update": update}))
    }

    /// The content of a running command's call with the output of `event`: what it wrote so far
    /// (ACP replaces a call's content), the end of it.
    fn live_output(&mut self, event: &CoreEvent) -> Option<Value> {
        let output = event
            .payload
            .get("output")
            .filter(|output| event.kind == kind::TOOL_UPDATE && output.is_object())?;
        let shown = self
            .outputs
            .entry(event.payload_str("id").unwrap_or("").to_string())
            .or_default();
        shown.push(
            output["offset"].as_u64().unwrap_or(shown.next),
            output["text"].as_str().unwrap_or(""),
        );
        Some(json!([{"type": "content", "content": text_block(&shown.text)}]))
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

    /// What a client that has the history needs to show the session as it is: `events` holds the
    /// last one of each of [`STATE_KINDS`]. A presented plan is shown and not asked again.
    pub fn current_state(&mut self, events: &[CoreEvent]) -> Vec<Outbound> {
        let mut shown: Vec<Outbound> = events.iter().flat_map(|event| self.map(event)).collect();
        shown.retain(|outbound| !matches!(outbound, Outbound::Plan { .. }));
        shown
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
        let extra = pick(&event.payload, PERMISSION_EXTRA);
        ish.insert("event".into(), event_meta(event, extra));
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

/// The members of `payload` named in `keys`, or null when it has none of them.
fn pick(payload: &Value, keys: &[&str]) -> Value {
    let out: Map<String, Value> = keys
        .iter()
        .filter_map(|key| Some(((*key).to_string(), payload.get(*key)?.clone())))
        .collect();
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

/// The whole payload, for a message that holds little of it.
fn whole(event: &CoreEvent) -> Value {
    json!({"payload": event.payload})
}

/// Payload members the standard ACP message cannot carry.
fn standard_extra(event: &CoreEvent) -> Value {
    let pick = |keys: &[&str]| pick(&event.payload, keys);
    match event.kind.as_str() {
        // a subagent's chunk is not the message's content: the chunk itself rides here
        kind::TOKEN | kind::THOUGHT if event.parent_tool_call_id.is_some() => {
            pick(&["attempt", "text"])
        }
        kind::TOKEN | kind::THOUGHT => pick(&["attempt"]),
        kind::TOOL_START => pick(&["allowed_by", "confinement"]),
        kind::TOOL_END => pick(&[
            "name",
            "kind",
            "raw_output_path",
            "duration_ms",
            "terminal_id",
            "signal",
            "refused",
        ]),
        kind::TOOL_UPDATE => pick(&["status", "name", "terminal_id", "output"]),
        kind::MODE_CHANGED => pick(&["reason"]),
        kind::AVAILABLE_COMMANDS => pick(&["commands"]),
        kind::PLAN_PRESENTED
        | kind::SESSION_INFO_CHANGED
        | kind::USAGE
        | kind::COMPACTION_STARTED
        | kind::COMPACTION
        | kind::WARNING
        | kind::STREAM_RETRY
        | kind::SANDBOX_STATE => whole(event),
        _ => Value::Null,
    }
}

fn extension(event: &CoreEvent) -> Outbound {
    Outbound::Extension(json!({"sessionId": event.session_id, "event": event.to_json()}))
}

/// `usage_update`, when both numbers are known.
fn usage_update(payload: &Value) -> Option<Value> {
    let mut update = json!({
        "sessionUpdate": "usage_update",
        "used": payload["context_used"].as_u64()?,
        "size": payload["context_window"].as_u64()?,
    });
    if let Some(amount) = payload["session_cost_usd"].as_f64() {
        update["cost"] = json!({"amount": amount, "currency": "USD"});
    }
    Some(update)
}

fn compaction_update(event: &CoreEvent) -> Value {
    let payload = &event.payload;
    let status = if event.kind == kind::COMPACTION_STARTED {
        "in_progress"
    } else {
        event.payload_str("status").unwrap_or("completed")
    };
    let mut update = json!({
        "sessionUpdate": "compaction_update",
        "compactionId": event.payload_str("compaction_id").unwrap_or(&event.event_id),
        "status": status,
    });
    if let Some(summary) = payload["summary"].as_str().filter(|text| !text.is_empty()) {
        update["summary"] = json!([text_block(summary)]);
    }
    let error = payload["error"]["message"]
        .as_str()
        .or(payload["error"].as_str());
    if let Some(error) = error {
        update["error"] = json!(error);
    }
    update
}

/// What a `stream_retry` that waits says; `None` when the next attempt starts at once.
fn retry_wait(event: &CoreEvent) -> Option<String> {
    let wait = event.payload["delay_ms"].as_u64();
    let wait = wait.filter(|ms| *ms > 0 && event.kind == kind::STREAM_RETRY)?;
    let reason = event
        .payload_str("reason")
        .unwrap_or("The model call failed");
    Some(format!(
        "{reason}. Trying again in {} s.",
        wait.div_ceil(1_000)
    ))
}

fn notice(title: &str) -> Value {
    json!({"sessionUpdate": "notice", "severity": "warning", "title": title})
}

/// What a user must know of a sandbox state in which something asked for is not enforced, or files of the workspace
/// are open that the sandbox keeps elsewhere.
fn sandbox_warning(state: &Value) -> Option<String> {
    let open = |member: &str| state[member] == "not_enforced";
    let limits: Vec<SandboxLimit> =
        serde_json::from_value(state["limits"].clone()).unwrap_or_default();
    let files = SandboxLimit::open_files(&limits);
    let what = match (open("files"), open("network")) {
        (true, true) => "Commands are not confined: they can write outside the workspace folders and use the network",
        (true, false) => "Commands can write outside the workspace folders",
        (false, true) => "Commands can use the network",
        (false, false) => return files.map(|files| format!("Commands are confined, but {files}.")),
    };
    let reason = state["reason"].as_str().map_or_else(String::new, |reason| {
        format!(" ({})", reason.replace('_', " "))
    });
    let files = files.map_or_else(String::new, |files| format!("; {files}"));
    Some(format!("{what}{reason}{files}."))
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

/// How the client names the files the session's tools name.
#[derive(Debug, Default)]
struct ClientNames {
    /// The session's working folder, as its tools name it.
    cwd: Option<std::path::PathBuf>,
    /// The client's folders in the session's sandbox, when the files are in one: `(name there, the client's name)`.
    sandbox: Option<Vec<(String, String)>>,
}

impl ClientNames {
    /// The absolute path of a file the client has. `None` also for one that only the sandbox has: the client would open
    /// another file of that name.
    fn location(&self, path: &str) -> Option<String> {
        match &self.sandbox {
            None => absolute_path(path, self.cwd.as_deref()),
            Some(folders) => client_path(&self.inside(path)?, folders),
        }
    }

    /// The absolute path to show with a diff: the client's own name, else the one in the sandbox.
    fn shown(&self, path: &str) -> Option<String> {
        match &self.sandbox {
            None => absolute_path(path, self.cwd.as_deref()),
            Some(folders) => {
                let inside = self.inside(path)?;
                client_path(&inside, folders).or(Some(inside))
            }
        }
    }

    /// `path` as an absolute POSIX path of the sandbox, with `.` and `..` folded.
    fn inside(&self, path: &str) -> Option<String> {
        if path.is_empty() || path.contains('\0') {
            return None;
        }
        let cwd = match path.starts_with('/') {
            true => "",
            false => self
                .cwd
                .as_ref()?
                .to_str()
                .filter(|cwd| cwd.starts_with('/'))?,
        };
        let mut parts = Vec::new();
        for part in cwd.split('/').chain(path.split('/')) {
            match part {
                "" | "." => {}
                ".." => drop(parts.pop()),
                part => parts.push(part),
            }
        }
        Some(format!("/{}", parts.join("/")))
    }
}

/// The client's name of `inside`, by the innermost of `folders` it lies in.
pub fn client_path(inside: &str, folders: &[(String, String)]) -> Option<String> {
    let covering = folders.iter().filter_map(|(there, own)| {
        let rest = inside.strip_prefix(there.trim_end_matches('/'))?;
        (rest.is_empty() || rest.starts_with('/')).then_some((there.len(), own, rest))
    });
    let (_, own, rest) = covering.max_by_key(|(length, ..)| *length)?;
    let mut path = std::path::PathBuf::from(own);
    path.extend(rest.split('/').filter(|part| !part.is_empty()));
    Some(path.to_string_lossy().into_owned())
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
fn locations_json(payload: &Value, names: &ClientNames) -> Value {
    let locations = payload
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|location| {
            let path = names.location(location.get("path")?.as_str()?)?;
            let mut location = location.clone();
            location["path"] = json!(path);
            Some(location)
        })
        .collect();
    Value::Array(locations)
}

fn tool_call_update_for_start(event: &CoreEvent, names: &ClientNames) -> Value {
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
        "locations": locations_json(p, names),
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
fn tool_call_update(event: &CoreEvent, names: &ClientNames, terminal: bool) -> Value {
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
    content.extend(p.get("diff").and_then(|diff| diff_item(diff, names)));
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
    });
    // left out, it stays as the call's start gave it
    if p.get("locations").is_some() {
        update["locations"] = locations_json(p, names);
    }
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
    let commands: Vec<Value> = event.payload["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|command| {
            let mut shown = json!({
                "name": command["name"],
                "description": command["description"].as_str().unwrap_or(""),
            });
            if let Some(hint) = command["input_hint"].as_str() {
                shown["input"] = json!({"hint": hint});
            }
            shown
        })
        .collect();
    json!({"sessionUpdate": "available_commands_update", "availableCommands": commands})
}

/// What a permission request carries beside ACP's own members.
const PERMISSION_EXTRA: &[&str] = &[
    "request_id",
    "from",
    "title",
    "kind",
    "locations",
    "options",
    "diff",
    "diff_omitted",
    "masked",
    "unconfined",
    "expires_at",
];

fn permission_params(event: &CoreEvent, names: &ClientNames) -> Value {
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
    let extra = pick(p, PERMISSION_EXTRA);
    let mut params = json!({
        "sessionId": event.session_id,
        "toolCall": {
            "toolCallId": p.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
            "title": p.get("title").and_then(Value::as_str).unwrap_or(tool),
            "name": tool,
            "kind": p.get("kind").and_then(Value::as_str).unwrap_or("other"),
            "status": "pending",
            "rawInput": p.get("arguments").cloned().unwrap_or(Value::Null),
            "locations": locations_json(p, names),
        },
        "options": options,
        "_meta": {"ish": {"event": event_meta(event, extra)}},
    });
    if let Some(diff) = p.get("diff").and_then(|diff| diff_item(diff, names)) {
        params["toolCall"]["content"] = json!([diff]);
    }
    params
}

/// A `{path, old_text, new_text}` as ACP's diff content; `None` when its path has no absolute form.
fn diff_item(diff: &Value, names: &ClientNames) -> Option<Value> {
    let mut item = json!({
        "type": "diff",
        "path": names.shown(diff.get("path")?.as_str()?)?,
        "newText": diff.get("new_text").cloned().unwrap_or(json!("")),
    });
    if let Some(old) = diff.get("old_text").filter(|old| !old.is_null()) {
        item["oldText"] = old.clone();
    }
    Some(item)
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
    let session_id = params.get("sessionId")?.as_str()?;
    // a request holds the call it is about, or (a question) nothing but itself
    let update = params
        .get("update")
        .or_else(|| params.get("toolCall"))
        .unwrap_or(params);
    let ish = update
        .get("_meta")
        .or_else(|| params.get("_meta"))?
        .get("ish")?;
    let meta = ish.get("event")?;
    let extra = meta.get("extra").cloned().unwrap_or(Value::Null);
    let extra_get = |key: &str| extra.get(key).cloned();
    let kind = meta.get("kind")?.as_str()?.to_string();
    let session_id = meta
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or(session_id);
    let mut payload = Map::new();
    match kind.as_str() {
        _ if extra.get("payload").is_some_and(Value::is_object) => {
            payload = extra["payload"].as_object().cloned()?;
        }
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
            for key in ["allowed_by", "confinement"] {
                if let Some(value) = extra_get(key) {
                    payload.insert(key.into(), value);
                }
            }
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
            let status = || update.get("status").filter(|_| kind == kind::TOOL_END);
            if let Some(status) = ish.get("outcome").or_else(status) {
                payload.insert("status".into(), status.clone());
            }
            if let (false, Some(locations)) =
                (payload.contains_key("locations"), update.get("locations"))
            {
                payload.insert("locations".into(), locations.clone());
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
                extra_get("commands").unwrap_or(json!([])),
            );
        }
        kind::MODE_CHANGED => {
            payload.insert("mode".into(), update.get("currentModeId")?.clone());
            if let Some(reason) = extra_get("reason") {
                payload.insert("reason".into(), reason);
            }
        }
        kind::PERMISSION_REQUESTED => {
            let tool_call = update;
            payload = extra.as_object().cloned().unwrap_or_default();
            payload.insert("tool_call_id".into(), tool_call.get("toolCallId")?.clone());
            payload.insert(
                "tool".into(),
                tool_call.get("name").cloned().unwrap_or(Value::Null),
            );
            payload.insert(
                "arguments".into(),
                tool_call.get("rawInput").cloned().unwrap_or(Value::Null),
            );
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
            {"id": "plan", "name": "Plan", "description": "The agent looks but changes nothing, and writes a plan."},
        ],
    })
}

/// The ACP `configOptions` for ish options. ACP has selects and booleans: `enum` options become
/// selects and `bool` options booleans. A free-text `string` option (an SDK agent's `model`) is a
/// select of its suggested values and always its current one, marked `_meta.ish.freeText`:
/// `session/set_config_option` takes any other text for it too. Without `booleans` (the client does
/// not know them) a `bool` option is a select of `on` and `off`: see [`option_value`].
pub fn config_options_acp(options: &[ConfigOption], booleans: bool) -> Value {
    let mut out = Vec::new();
    for option in options {
        let mut entry = json!({
            "id": option.key,
            "name": option.name,
            "description": option.description,
            "currentValue": option.value,
        });
        match option.value_type.as_str() {
            "bool" if booleans => entry["type"] = json!("boolean"),
            "bool" => {
                let word = |on: bool| if on { "on" } else { "off" };
                entry["type"] = json!("select");
                entry["currentValue"] = json!(word(option.value == true));
                entry["options"] = json!([
                    {"value": "on", "name": "On"},
                    {"value": "off", "name": "Off"},
                ]);
            }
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

/// The value of option `key` a client sent: `on` and `off` stand for a `bool` option's values.
pub fn option_value(options: &[ConfigOption], key: &str, value: Value) -> Value {
    let is_bool = options
        .iter()
        .any(|option| option.key == key && option.value_type == "bool");
    match value.as_str() {
        Some("on") if is_bool => json!(true),
        Some("off") if is_bool => json!(false),
        _ => value,
    }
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
/// `auth/status` and `logout`. `_meta.ish` lists ish's own `requests` and notifications;
/// `title` says that a session's title can be set.
pub fn initialize_result(
    agent_name: &str,
    agent_version: &str,
    auth_env_names: &[String],
    terminal: Option<&TerminalAuth>,
    account: bool,
    requests: &[&str],
    title: bool,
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
            "sessionCapabilities": {
                "additionalDirectories": {},
                "close": {},
                "delete": {},
                "list": {},
                "resume": {},
            },
        },
        "authMethods": auth_methods,
        "agentInfo": {"name": agent_name, "title": agent_name, "version": agent_version},
        "_meta": {"ish": {
            "methods": requests,
            "notifications": [super::method::ISH_SESSION_EVENT],
        }},
    });
    if title {
        result["agentCapabilities"]["sessionCapabilities"]["title"] = json!({});
    }
    if account {
        result["agentCapabilities"]["auth"] = json!({"status": {}, "logout": {}});
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::PermissionOption;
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
        let shown = config_options_acp(
            &[
                option("model", json!("b"), vec![json!("a"), json!("b")]),
                option("effort", json!("mine"), vec![json!("a")]),
                option("unset", json!(""), vec![json!("a")]),
                option("null", Value::Null, vec![]),
            ],
            true,
        );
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
        let options = json!(PermissionOption::once_options());
        let requested = event(
            kind::PERMISSION_REQUESTED,
            4,
            json!({"request_id": "r1", "tool_call_id": "c1", "from": "helper", "tool": "bash",
                   "arguments": {"command": "ls"}, "title": "bash ls", "kind": "execute",
                   "locations": [], "masked": true, "options": options}),
        );
        let mut live = Mapper::live();
        let Outbound::Permission { request_id, params } = &live.map(&requested)[0] else {
            panic!()
        };
        assert_eq!(request_id, "r1");
        assert_eq!(params["options"][0]["optionId"], "allow_once");
        let rebuilt = update_to_core(params).unwrap();
        assert_eq!(rebuilt.payload, requested.payload);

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

    /// `docs/ui-contract.md` is written from `contract.json`: the ACP form of each event kind and
    /// the error codes. `ISH_WRITE_ACP_CONTRACT=1` writes the file anew.
    #[cfg(feature = "acp-validate")]
    fn the_forms_are_those_of_the_ui_contract(samples: &[(&str, Value)]) {
        let forms = |mapper: &mut Mapper, event: &CoreEvent| -> Value {
            let out = mapper.map(event);
            // no form is an event that waits to go as an extension; one that does not wait is dropped
            if out.is_empty() && mapper.take_pending().is_empty() {
                return json!(["not sent"]);
            }
            let sent = out.into_iter().map(|out| match out {
                Outbound::Update(params) => params["update"]["sessionUpdate"].clone(),
                Outbound::Permission { .. } | Outbound::Plan { .. } => {
                    json!(crate::acp::method::SESSION_REQUEST_PERMISSION)
                }
                Outbound::Question { .. } => json!(crate::acp::method::ELICITATION_CREATE),
                Outbound::Extension(_) => json!(crate::acp::method::ISH_SESSION_EVENT),
            });
            sent.collect()
        };
        let events: Map<String, Value> = samples
            .iter()
            .map(|(name, payload)| {
                let event = event(name, 1, payload.clone());
                let every = Mapper::live().for_client(every_capability());
                let row = json!({
                    "live": forms(&mut Mapper::live(), &event),
                    "live_with_every_capability": forms(&mut { every }, &event),
                    "replay": forms(&mut Mapper::replay(std::slice::from_ref(&event)), &event),
                });
                (name.to_string(), row)
            })
            .collect();
        let errors: Vec<Value> = UiErrorCode::ALL
            .iter()
            .map(|code| {
                json!({"code": code.as_str(), "http": code.http_status(), "json_rpc": code.jsonrpc()})
            })
            .collect();
        let now = json!({"events": events, "errors": errors});
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/acp/contract.json");
        if std::env::var_os("ISH_WRITE_ACP_CONTRACT").is_some() {
            let text = serde_json::to_string_pretty(&now).unwrap();
            std::fs::write(path, text + "\n").unwrap();
        }
        let kept: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            now, kept,
            "run this test with ISH_WRITE_ACP_CONTRACT=1, then sdks/conformance/ui_contract.py"
        );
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
                json!({"id": "c", "output": {"offset": 0, "text": "partial", "truncated": false}}),
            ),
            (
                kind::TOOL_END,
                json!({"id": "c", "name": "edit", "status": "completed", "kind": "edit", "locations": [], "result": "ok", "diff": {"path": "a", "old_text": null, "new_text": "b"}}),
            ),
            (
                kind::PLAN,
                json!({"entries": [{"content": "a", "priority": "medium", "status": "in_progress"}]}),
            ),
            (
                kind::USAGE,
                json!({"total_tokens": 3, "context_used": 3, "context_window": 9, "session_cost_usd": 0.1}),
            ),
            (kind::MODE_CHANGED, json!({"mode": "plan", "reason": "set"})),
            (
                kind::CONFIG_CHANGED,
                json!({"key": "k", "value": "v", "options": []}),
            ),
            (
                kind::AVAILABLE_COMMANDS,
                json!({"commands": [{"name": "x", "description": "does x", "input_hint": "what", "kind": "builtin"}]}),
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
                kind::SUBAGENT,
                json!({"tool_call_id": "c", "name": "n", "task": "t", "content": "a",
                       "stop_reason": "end_turn"}),
            ),
            (
                kind::COMPACTION,
                json!({"compaction_id": "k", "status": "completed", "kind": "summary", "summary": "s",
                       "archive_id": "a", "messages_before": 9, "messages_after": 3, "removed_messages": 7,
                       "kept_messages": 1, "summary_calls": 1, "context_used_before": 90, "context_used": 20}),
            ),
            (
                kind::STREAM_RETRY,
                json!({"attempt": 2, "reason": "HTTP 429", "status": 429, "delay_ms": 120_000}),
            ),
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
                json!({"request_id": "r", "tool_call_id": "c", "tool": "bash", "arguments": {}, "options": PermissionOption::once_options(),
                       "diff": {"path": "/a", "old_text": "a", "new_text": "b"}}),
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
            (
                kind::QUEUE_CHANGED,
                json!({"change": "held", "held": true, "reason": "cancelled"}),
            ),
            (
                kind::QUESTION_REQUESTED,
                json!({"request_id": "q", "tool_call_id": "c", "question": "Which?", "multiple": true, "allow_text": true,
                       "options": [{"id": "o1", "label": "A", "description": "first"}, {"id": "o2", "label": "B"}]}),
            ),
            (
                kind::QUESTION_RESOLVED,
                json!({"request_id": "q", "outcome": "answered", "selected": ["o1"]}),
            ),
            (
                kind::PLAN_PRESENTED,
                json!({"request_id": "p", "tool_call_id": "c", "revision": 1, "text": "# Plan",
                       "options": crate::acp::client::plan_options()}),
            ),
            (
                kind::PLAN_RESOLVED,
                json!({"request_id": "p", "outcome": "approved", "mode": "ask"}),
            ),
            (
                kind::RULES_CHANGED,
                json!({"change": "removed", "rule": {"rule_id": "r1"}}),
            ),
            (
                kind::TRUST_CHANGED,
                json!({"path": "/w", "state": "untrusted", "content_hash": "h", "asks": {}}),
            ),
            (
                kind::FOLDERS_CHANGED,
                json!({"cwd": "/w", "folders": [], "excluded": []}),
            ),
            (
                kind::HOOK_RUN,
                json!({"run_id": "h", "hook_id": "0", "source": "user", "event": "turn_end", "state": "started"}),
            ),
            (
                kind::SANDBOX_STATE,
                json!({"mode": "workspace", "files": "not_enforced", "network": "not_enforced", "backend": "none",
                       "write_roots": [], "limits": [], "reason": "no_backend"}),
            ),
            (
                kind::COMPACTION_STARTED,
                json!({"compaction_id": "k", "trigger": "requested"}),
            ),
            (
                kind::CHECKPOINT_CREATED,
                json!({"checkpoint_id": "k1", "number": 1, "source": "turn", "files": "available", "not_recorded": []}),
            ),
            (
                kind::CHECKPOINT_RESTORED,
                json!({"checkpoint_id": "k1", "restore": "files", "undo_checkpoint_id": "k2", "head_moved": false, "notes": []}),
            ),
            (
                kind::CHECKPOINTS_CHANGED,
                json!({"cleared_through": "k1", "freed_bytes": 1}),
            ),
            (
                kind::FILES_CHANGED,
                json!({"turn_id": "t", "files": [], "truncated": false}),
            ),
            (
                kind::SESSION_INFO_CHANGED,
                json!({"title": "T", "title_source": "user"}),
            ),
            (kind::SESSION_FORKED, json!({"from_session_id": "s0"})),
        ];
        assert_eq!(samples.len(), kind::ALL.len(), "a sample for every kind");
        the_forms_are_those_of_the_ui_contract(&samples);
        let mut validator = Validator::new();
        let mut next_id = 1;
        let (nothing, everything) = (ClientCaps::default(), every_capability());
        let mut live = Mapper::live();
        for (caps, parent) in [
            (everything, None),
            (everything, Some("task:1")),
            (nothing, Some("task:1")),
            (nothing, None),
        ] {
            live = Mapper::live().for_client(caps);
            for (index, (name, payload)) in samples.iter().enumerate() {
                let event = CoreEvent {
                    parent_tool_call_id: parent.map(str::to_string),
                    ..event(name, index as u64 + 1, payload.clone())
                };
                for out in live.map(&event) {
                    let (method, params, answer) = match out {
                        Outbound::Update(params) => {
                            validator
                                .validate(
                                    Direction::AgentToClient,
                                    &crate::acp::jsonrpc::notification("session/update", params),
                                )
                                .unwrap_or_else(|e| panic!("{name}: {e}"));
                            continue;
                        }
                        Outbound::Permission { params, .. } => (
                            "session/request_permission",
                            params,
                            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
                        ),
                        Outbound::Plan { params, .. } => (
                            "session/request_permission",
                            params,
                            json!({"outcome": {"outcome": "selected", "optionId": "approve_ask"}}),
                        ),
                        Outbound::Question { params, .. } => {
                            assert!(caps.elicitation_form, "asked a client that has no forms");
                            (
                                "elicitation/create",
                                params,
                                json!({"action": "accept", "content": {"choice": ["o1"], "text": "x"}}),
                            )
                        }
                        // (sent at once: nothing else is while a call waits)
                        Outbound::Extension(params) => {
                            assert_eq!(event.kind, kind::STREAM_RETRY);
                            validator
                                .validate(
                                    Direction::AgentToClient,
                                    &crate::acp::jsonrpc::notification(
                                        crate::acp::method::ISH_SESSION_EVENT,
                                        params,
                                    ),
                                )
                                .unwrap_or_else(|e| panic!("{name}: {e}"));
                            continue;
                        }
                    };
                    assert_eq!(update_to_core(&params), Some(event.clone()));
                    let id = json!(next_id);
                    next_id += 1;
                    validator
                        .validate(
                            Direction::AgentToClient,
                            &crate::acp::jsonrpc::request(&id, method, params),
                        )
                        .unwrap_or_else(|e| panic!("{name}: {e}"));
                    validator
                        .validate(
                            Direction::ClientToAgent,
                            &crate::acp::jsonrpc::result(&id, answer),
                        )
                        .unwrap_or_else(|e| panic!("{name}: {e}"));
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
            let event = event(
                name,
                1,
                json!({"request_id": "r", "tool_call_id": "c", "id": "c", "text": "t"}),
            );
            let mut out = replay.map(&event);
            // a finished subagent is told only to a client that shows subagents
            if *name == kind::SUBAGENT {
                assert!(out.is_empty(), "{out:?}");
                out = Mapper::replay(&[])
                    .for_client(every_capability())
                    .map(&event);
            }
            assert!(!out.is_empty(), "{name} has a replay form");
            assert!(
                out.iter()
                    .all(|o| matches!(o, Outbound::Update(_) | Outbound::Extension(_))),
                "a replay never asks"
            );
        }
    }

    fn every_capability() -> ClientCaps {
        ClientCaps {
            fs: true,
            terminal: true,
            elicitation_form: true,
            boolean_options: true,
            compaction: true,
            notices: true,
            subagents: true,
            plan: true,
        }
    }

    /// What a client without the capability gets as an extension event, one with it gets as the
    /// standard message, from which the exact event can be rebuilt.
    #[test]
    fn a_capability_turns_an_extension_event_into_a_standard_message() {
        for (kind, update, payload) in [
            (
                kind::COMPACTION_STARTED,
                "compaction_update",
                json!({"compaction_id": "k", "trigger": "automatic"}),
            ),
            (
                kind::COMPACTION,
                "compaction_update",
                json!({"compaction_id": "k", "status": "failed", "error": {"message": "no model"}}),
            ),
            (
                kind::WARNING,
                "notice",
                json!({"code": "disk_full", "message": ""}),
            ),
            (
                kind::SANDBOX_STATE,
                "notice",
                json!({"files": "enforced", "network": "not_enforced", "reason": "no_backend"}),
            ),
        ] {
            let event = event(kind, 1, payload);
            let mut plain = Mapper::live();
            assert!(plain.map(&event).is_empty(), "{kind}");
            assert_eq!(plain.take_pending(), vec![event.to_json()]);
            let sent = update_of(&mut Mapper::live().for_client(every_capability()), &event);
            assert_eq!(sent["sessionUpdate"], update);
        }
    }

    /// While a call waits before a retry no other update is sent: the client is told at once why nothing
    /// happens, after the events that waited for the next update. A retry without a wait tells nothing.
    #[test]
    fn a_wait_before_a_retry_is_told_at_once() {
        let retry = |delay: u64| {
            let reason = "HTTP 429: the provider asked to wait 120 s";
            event(
                kind::STREAM_RETRY,
                2,
                json!({"attempt": 2, "reason": reason, "status": 429, "delay_ms": delay}),
            )
        };
        let usage = event(kind::USAGE, 1, json!({"total_tokens": 3}));
        let mut plain = Mapper::live();
        assert!(plain.map(&usage).is_empty());
        let told = [&usage, &retry(120_000)].map(extension);
        assert_eq!(plain.map(&retry(120_000)), told);
        assert!(plain.take_pending().is_empty());
        assert!(plain.map(&retry(0)).is_empty());

        let mut shows = Mapper::live().for_client(every_capability());
        let sent = shows.map(&retry(120_000));
        let [Outbound::Update(params)] = &sent[..] else {
            panic!("{sent:?}")
        };
        assert_eq!(params["update"]["sessionUpdate"], "notice");
        assert_eq!(
            params["update"]["title"],
            "HTTP 429: the provider asked to wait 120 s. Trying again in 120 s."
        );
        assert_eq!(update_to_core(params), Some(retry(120_000)));
        assert!(shows.map(&retry(0)).is_empty());
    }

    #[test]
    fn a_sandbox_that_leaves_files_open_is_a_notice_that_says_what_helps() {
        let said = |network: &str, limits: Value| {
            let state = json!({"files": "enforced", "network": network, "limits": limits});
            sandbox_warning(&state)
        };
        let open = json!(["git_config_writable", "file_metadata_writable"]);
        let both = said("not_enforced", open.clone()).unwrap();
        assert!(
            both.starts_with("Commands can use the network; this Linux"),
            "{both}"
        );
        let files = said("enforced", open).unwrap();
        assert!(files.contains("git's settings and hooks"), "{files}");
        assert!(files.contains("unprivileged user namespaces"), "{files}");
        assert_eq!(said("enforced", json!(["git_config_writable"])), None);
    }

    #[test]
    fn usage_is_a_standard_update_once_both_numbers_are_known() {
        let usage = |payload: Value| event(kind::USAGE, 1, payload);
        let known = usage(
            json!({"context_used": 5, "context_window": 100, "session_cost_usd": 0.5, "input_tokens": 3}),
        );
        let sent = update_of(&mut Mapper::live(), &known);
        assert_eq!((&sent["used"], &sent["size"]), (&json!(5), &json!(100)));
        assert_eq!(sent["cost"], json!({"amount": 0.5, "currency": "USD"}));
        let unpriced =
            usage(json!({"context_used": 5, "context_window": 100, "session_cost_usd": null}));
        assert_eq!(update_of(&mut Mapper::live(), &unpriced).get("cost"), None);
        let unknown = usage(json!({"context_used": 5, "context_window": null}));
        assert!(Mapper::live().map(&unknown).is_empty());
    }

    /// The call shows what the command wrote so far, the end of it, with a mark where a part is
    /// missing.
    #[test]
    fn live_output_adds_up_in_the_calls_content() {
        let mut mapper = Mapper::live();
        let mut part = |offset: u64, text: &str| {
            let event = event(
                kind::TOOL_UPDATE,
                1,
                json!({"id": "c", "output": {"offset": offset, "text": text, "truncated": false}}),
            );
            let update = update_of(&mut mapper, &event);
            assert_eq!(update.get("locations"), None, "the start's stay");
            shown(&update).remove(0)
        };
        assert_eq!(part(0, "one\n"), "one\n");
        assert_eq!(part(4, "two\n"), "one\ntwo\n");
        assert_eq!(part(20, "ten\n"), "one\ntwo\n\n…\nten\n");
        let long = "é".repeat(OUTPUT_SHOWN);
        assert!(part(24, &long).len() <= OUTPUT_SHOWN);
    }

    /// A client that shows subagents gets each as a session: announced once, its updates under
    /// its own id, its permission requests under the parent's, and its end.
    #[test]
    fn a_subagent_is_a_session_of_its_own_for_a_client_that_shows_them() {
        let mut mapper = Mapper::live().for_client(every_capability());
        let start = json!({"id": "call.1", "name": "task", "title": "look around", "kind": "other",
                           "arguments": {}, "locations": []});
        mapper.map(&event(kind::TOOL_START, 1, start));
        let said = child(kind::TOKEN, 2, "call.1", "hi");
        let out = mapper.map(&said);
        let params: Vec<&Value> = out
            .iter()
            .map(|out| match out {
                Outbound::Update(params) => params,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(params[0]["sessionId"], "s1");
        assert_eq!(params[0]["update"]["sessionId"], "s1_call_1");
        assert_eq!(params[0]["update"]["title"], "look around");
        assert_eq!(params[0]["update"]["state"]["state"], "running");
        assert_eq!(params[1]["sessionId"], "s1_call_1");
        assert_eq!(params[1]["update"]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(update_to_core(params[1]).as_ref(), Some(&said));
        assert_eq!(mapper.map(&child(kind::TOKEN, 3, "call.1", "!")).len(), 1);

        let asked = CoreEvent {
            parent_tool_call_id: Some("call.1".into()),
            ..event(
                kind::PERMISSION_REQUESTED,
                4,
                json!({"request_id": "r", "tool_call_id": "c", "tool": "bash", "options": []}),
            )
        };
        let out = mapper.map(&asked);
        let (Outbound::Update(state), Outbound::Permission { params, .. }) = (&out[0], &out[1])
        else {
            panic!("{out:?}")
        };
        assert_eq!(state["update"]["state"]["state"], "requires_action");
        assert_eq!(params["sessionId"], "s1");

        let end = json!({"id": "call.1", "name": "task", "status": "completed", "result": "done"});
        let out = mapper.map(&event(kind::TOOL_END, 5, end));
        let Outbound::Update(ended) = &out[1] else {
            panic!("{out:?}")
        };
        assert_eq!(ended["update"]["state"]["stopReason"], "end_turn");
    }

    #[test]
    fn a_bool_option_is_a_select_for_a_client_without_booleans() {
        let options = [ConfigOption {
            key: "planner".into(),
            name: "Planner".into(),
            description: String::new(),
            value_type: "bool".into(),
            value: json!(true),
            allowed_values: Vec::new(),
            category: None,
        }];
        assert_eq!(config_options_acp(&options, true)[0]["currentValue"], true);
        let shown = config_options_acp(&options, false);
        assert_eq!(
            (&shown[0]["type"], &shown[0]["currentValue"]),
            (&json!("select"), &json!("on"))
        );
        assert_eq!(
            option_value(&options, "planner", json!("off")),
            json!(false)
        );
        assert_eq!(option_value(&options, "planner", json!(true)), json!(true));
        assert_eq!(option_value(&options, "other", json!("off")), json!("off"));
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

    /// ACP names files as the client does. A file that only the sandbox has is no place the client could open.
    #[test]
    fn files_in_a_sandbox_have_the_clients_names() {
        let folders = vec![
            ("/src".to_string(), "/home/me/project".to_string()),
            ("/src/lib".to_string(), "/home/me/lib".to_string()),
        ];
        let start = event(
            kind::TOOL_START,
            1,
            json!({"id": "c", "name": "read", "kind": "read", "title": "read", "arguments": {}, "locations": [
                {"path": "a.txt"}, {"path": "/src/lib/b"}, {"path": "/srcs/c"}, {"path": "/src/../etc/hosts"}]}),
        );
        let mut mapper = Mapper::live()
            .with_cwd(Some("/src/x/.."))
            .in_sandbox(Some(folders.clone()));
        let update = update_of(&mut mapper, &start);
        let paths: Vec<&Value> = update["locations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| &l["path"])
            .collect();
        // The client's name of its folder stays as it gave it; what is below is joined as this system joins.
        let own = |folder: &str, name: &str| std::path::Path::new(folder).join(name);
        assert_eq!(
            paths,
            [
                &json!(own("/home/me/project", "a.txt")),
                &json!(own("/home/me/lib", "b"))
            ]
        );
        let names = ClientNames {
            cwd: Some("/src".into()),
            sandbox: Some(folders),
        };
        assert_eq!(names.shown("/tmp/x").unwrap(), "/tmp/x");
        assert_eq!(names.shown("/src").unwrap(), "/home/me/project");
    }
}

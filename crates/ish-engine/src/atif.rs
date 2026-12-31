//! ATIF trajectories (the Agent Trajectory Interchange Format, readable by any runner that drives a CLI agent).
//!
//! The writer turns the run's [`StreamEvent`]s into ATIF-v1.7 steps, one agent step per model reply: the reply's text,
//! reasoning and metrics, every tool call it made and every call's result. A step is closed when the next model call
//! begins (its first text, reasoning or usage), at a compaction and at the end of the run.
//!
//! The file is valid JSON after every write, so a process killed at any moment leaves a parseable trajectory: it is
//! replaced by a rename after each finished step and each tool result (the open step is written with the results it has
//! so far). Each write costs what changed, not the size of the file: the finished steps are written once to each of
//! three files, the trajectory, a spare beside it (`<path>.ish-next`) and the one replaced last (`<path>.ish-prev`),
//! which take turns: the spare is brought up to date by appending and renamed over the trajectory, the replaced file
//! rests for one write and is then the spare. A reader that opened the trajectory reads the document it opened as long
//! as no more than two later writes happen while it reads. Finished steps are not kept in memory for long.
//!
//! Fidelity does not depend on what the model saw: a step holds the whole output of a call (`full_result`, which the
//! core sends masked and checked like the model's text), not the capped inline `result`. Where the event has none (an
//! output over 16 MiB, one that is not UTF-8, one a guardrail holds back) the step holds the inline `result`, and
//! `extra.raw_output_path` names the file with the whole of it. This module never reads that file.
//!
//! Event contract (`StreamEvent.event_type`, `data`):
//! - `token` (string): text of the agent's reply.
//! - `reasoning` (string or `{text}`): the model's reasoning for the step.
//! - `tool_start` `{id, name, arguments}`: a call, with its full arguments.
//! - `tool_end` `{id, result, raw_output_path?}`: its result; the file at `raw_output_path` wins over `result`.
//! - `usage` `{prompt_tokens, completion_tokens, cached_tokens?, cost_usd?, reasoning_tokens?, cache_write_tokens?}`:
//!   metrics of the model reply (the last two under the metrics' `extra`).
//! - `compaction` `{summary, ...}`: a context compaction, stored as a system step with its summary.
//! - `subagent` `{parent_call_id, name, history, events, ...}` or `{parent_call_id, trajectory}`: a finished
//!   subagent. Its own trajectory is embedded in the top-level `subagent_trajectories` list with a `trajectory_id`,
//!   and the result of the call that started it refers to it (`subagent_trajectory_ref: [{trajectory_id}]`).

use chrono::{SecondsFormat, Utc};
use ish_data_plane::events::{kind, ContentPart, CoreEvent};
use ish_data_plane::types::{ChatMessage, MessagePart, StreamEvent};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "ATIF-v1.7";

/// What follows the trajectory's file name in the name of its spare.
const SPARE_SUFFIX: &str = ".ish-next";
/// What follows the trajectory's file name in the name of the file replaced last, which rests for one write before
/// it is the spare, so that a reader that opened it is not reading a file being written.
const PREVIOUS_SUFFIX: &str = ".ish-prev";
/// What follows the trajectory's file name in the second name the file being replaced has for a moment.
const REPLACED_SUFFIX: &str = ".ish-old";

/// The folder of a trajectory's subagent trajectory files: the trajectory file's name with this suffix, next to it.
const SUBAGENTS_SUFFIX: &str = ".subagents";
/// The most characters of a subagent's name in its file's name.
const SUBAGENT_NAME_LIMIT: usize = 64;

#[derive(Default)]
struct OpenStep {
    message: String,
    reasoning: String,
    tool_calls: Vec<Value>,
    results: Vec<Value>,
    metrics: Option<Value>,
    raw_output_paths: Map<String, Value>,
    started: String,
}

impl OpenStep {
    fn is_empty(&self) -> bool {
        self.message.is_empty()
            && self.reasoning.is_empty()
            && self.tool_calls.is_empty()
            && self.metrics.is_none()
    }

    /// The model call of this step has ended: its usage arrived, or its tool calls started.
    fn reply_ended(&self) -> bool {
        self.metrics.is_some() || !self.tool_calls.is_empty()
    }

    fn has_call(&self, id: &str) -> bool {
        self.tool_calls
            .iter()
            .any(|call| call.get("tool_call_id").and_then(Value::as_str) == Some(id))
    }

    /// The ATIF step, numbered `step_id`; `None` when nothing was recorded.
    fn render(&self, step_id: usize, model: &str) -> Option<Value> {
        if self.is_empty() {
            return None;
        }
        let mut step = Map::new();
        step.insert("step_id".into(), json!(step_id));
        if !self.started.is_empty() {
            step.insert("timestamp".into(), json!(self.started));
        }
        step.insert("source".into(), json!("agent"));
        step.insert("model_name".into(), json!(model));
        step.insert("message".into(), json!(self.message));
        if !self.reasoning.is_empty() {
            step.insert("reasoning_content".into(), json!(self.reasoning));
        }
        if !self.tool_calls.is_empty() {
            step.insert("tool_calls".into(), Value::Array(self.tool_calls.clone()));
            step.insert("observation".into(), json!({"results": self.results}));
        }
        if let Some(metrics) = &self.metrics {
            step.insert("metrics".into(), metrics.clone());
        }
        if !self.raw_output_paths.is_empty() {
            let mut extra = Map::new();
            if self.raw_output_paths.len() == 1 {
                if let Some(path) = self.raw_output_paths.values().next() {
                    extra.insert("raw_output_path".into(), path.clone());
                }
            }
            extra.insert(
                "raw_output_paths".into(),
                Value::Object(self.raw_output_paths.clone()),
            );
            step.insert("extra".into(), Value::Object(extra));
        }
        Some(Value::Object(step))
    }
}

/// An embedded subagent trajectory: held, or in the file it was written to.
enum Embedded {
    Inline(String),
    /// The file, from the trajectory file's folder, `/` between the parts.
    File(String),
}

/// What follows the finished steps in the document.
struct Tail<'a> {
    /// The open step, if any, and the end of the steps.
    steps: String,
    /// The subagent trajectories to embed here.
    embedded: &'a [Embedded],
    end: String,
}

impl Tail<'_> {
    /// Writes the tail to `out`, the files named relative to `folder`; the bytes written.
    fn write(&self, out: &mut impl Write, folder: &Path) -> std::io::Result<u64> {
        let mut written = 0;
        let mut put = |out: &mut dyn Write, text: &str| {
            written += text.len() as u64;
            out.write_all(text.as_bytes())
        };
        put(out, &self.steps)?;
        let mut files = 0;
        for (index, embedded) in self.embedded.iter().enumerate() {
            put(
                out,
                if index == 0 {
                    ",\"subagent_trajectories\":["
                } else {
                    ","
                },
            )?;
            match embedded {
                Embedded::Inline(text) => put(out, text)?,
                Embedded::File(file) => {
                    let mut path = folder.to_path_buf();
                    path.extend(file.split('/'));
                    files += std::io::copy(&mut std::fs::File::open(path)?, out)?;
                }
            }
        }
        if !self.embedded.is_empty() {
            put(out, "]")?;
        }
        put(out, &self.end)?;
        Ok(written + files)
    }
}

/// Turns events into steps. Finished steps are handed out encoded ([`StepBuilder::take_committed`]); the open step,
/// the embedded subagent trajectories and the head are rendered on demand.
struct StepBuilder {
    model: String,
    session_id: String,
    /// Steps finished so far (the next step's id is this plus one).
    finished: usize,
    /// Encoded finished steps not yet taken.
    committed: Vec<String>,
    open: Option<OpenStep>,
    /// Subagent references waiting for their call's result, by call id.
    pending_refs: HashMap<String, Vec<Value>>,
    /// The subagent trajectories, embedded in the document when the run ends.
    subagents: Vec<Embedded>,
    subagent_ids: HashSet<String>,
    /// The folder for the subagent trajectory files, relative to the trajectory file's folder. With one, a
    /// subagent's trajectory is written once to a file of its own when the subagent ends and embedded in the
    /// document only at the end, so no write during the run repeats it. Without one it is embedded from the start.
    subagent_folder: Option<String>,
    /// Subagent trajectory files not written yet: the place in `subagents`, and the content.
    unwritten: Vec<(usize, String)>,
    /// A subagent's own steps: a stored output stays the view the model saw, so that a run with
    /// many subagents does not hold every output.
    child: bool,
    /// When what is recorded now happened.
    clock: Clock,
}

/// When the steps being recorded happened.
#[derive(Clone)]
enum Clock {
    /// As they are recorded.
    Live,
    /// At this time (an event read back from a log).
    At(String),
    /// Not known: the steps get no time.
    Unknown,
}

impl Clock {
    fn stamp(&self) -> Option<String> {
        match self {
            Clock::Live => Some(now()),
            Clock::At(time) => Some(time.clone()),
            Clock::Unknown => None,
        }
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// JSON text with U+2028 and U+2029 escaped (valid JSON either way, but some line-oriented readers split on them).
pub fn encode(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "{}".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

impl StepBuilder {
    fn new(model: &str, session_id: &str) -> Self {
        Self {
            model: model.into(),
            session_id: session_id.into(),
            finished: 0,
            committed: Vec::new(),
            open: None,
            pending_refs: HashMap::new(),
            subagents: Vec::new(),
            subagent_ids: HashSet::new(),
            subagent_folder: None,
            unwritten: Vec::new(),
            child: false,
            clock: Clock::Live,
        }
    }

    fn push_step(&mut self, mut step: Value) {
        let object = step.as_object_mut().expect("step is an object");
        object.insert("step_id".into(), json!(self.finished + 1));
        if let Some(time) = self.clock.stamp() {
            object
                .entry("timestamp")
                .or_insert_with(|| Value::String(time));
        }
        self.finished += 1;
        self.committed.push(encode(&step));
    }

    fn close_open(&mut self) {
        let Some(open) = self.open.take() else { return };
        if let Some(step) = open.render(self.finished + 1, &self.model) {
            self.finished += 1;
            self.committed.push(encode(&step));
        }
    }

    fn open_mut(&mut self) -> &mut OpenStep {
        let clock = &self.clock;
        self.open.get_or_insert_with(|| OpenStep {
            started: clock.stamp().unwrap_or_default(),
            ..OpenStep::default()
        })
    }

    /// Feeds one event built here.
    fn feed(&mut self, event_type: &str, data: Value) {
        self.on_event(&StreamEvent {
            event_type: event_type.to_string(),
            data,
            ..Default::default()
        });
    }

    fn take_committed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.committed)
    }

    /// The steps there would be if the run ended now.
    fn total_steps(&self) -> usize {
        self.finished + usize::from(self.open.as_ref().is_some_and(|open| !open.is_empty()))
    }

    /// `{"schema_version": …, "agent": {…}, "steps": [`, the start of the document.
    fn head(&self, trajectory_id: Option<&str>) -> String {
        let mut head = format!(
            "{{\"schema_version\":{},\"session_id\":{},",
            encode(&json!(SCHEMA_VERSION)),
            encode(&json!(self.session_id))
        );
        if let Some(id) = trajectory_id {
            head.push_str(&format!("\"trajectory_id\":{},", encode(&json!(id))));
        }
        head.push_str(&format!(
            "\"agent\":{},\"steps\":[",
            encode(&json!({
                "name": "ish",
                "version": env!("CARGO_PKG_VERSION"),
                "model_name": self.model,
            }))
        ));
        head
    }

    /// What follows the finished steps: the open step, the end of the steps and, at the end of the run, the embedded
    /// subagent trajectories and the final metrics.
    fn tail(&self, final_metrics: Option<Value>) -> Tail<'_> {
        let mut tail = String::new();
        if let Some(step) = self
            .open
            .as_ref()
            .and_then(|open| open.render(self.finished + 1, &self.model))
        {
            if self.finished > 0 {
                tail.push(',');
            }
            tail.push_str(&encode(&step));
        }
        tail.push(']');
        let embed = final_metrics.is_some() || self.subagent_folder.is_none();
        let mut end = String::new();
        if let Some(mut metrics) = final_metrics {
            if let Some(object) = metrics.as_object_mut() {
                object.insert("total_steps".into(), json!(self.total_steps()));
            }
            end.push_str(",\"final_metrics\":");
            end.push_str(&encode(&metrics));
        }
        end.push('}');
        Tail {
            steps: tail,
            embedded: if embed { &self.subagents } else { &[] },
            end,
        }
    }

    /// Feeds one event. Returns whether a tool result was recorded or a step finished (the moments the file is
    /// written).
    fn on_event(&mut self, event: &StreamEvent) -> bool {
        let data = &event.data;
        match event.event_type.as_str() {
            "token" | "thought" | "reasoning" | "thinking" => {
                let text = data
                    .as_str()
                    .or_else(|| data.get("text").and_then(Value::as_str))
                    .unwrap_or("");
                // Text after a reply's usage (which ends the model call) or after its tool calls is the next
                // model reply, also when the reply before it made no call that ran (its call was rejected).
                let next_reply = self.open.as_ref().is_some_and(OpenStep::reply_ended);
                if next_reply {
                    self.close_open();
                }
                let open = self.open_mut();
                if event.event_type == "token" {
                    open.message.push_str(text);
                } else {
                    open.reasoning.push_str(text);
                }
                next_reply
            }
            "usage" => {
                // A reply's usage after its tool calls, or a second usage, is the next model reply.
                let next_reply = self.open.as_ref().is_some_and(OpenStep::reply_ended);
                if next_reply {
                    self.close_open();
                }
                let mut metrics = Map::new();
                for key in [
                    "prompt_tokens",
                    "completion_tokens",
                    "cached_tokens",
                    "cost_usd",
                ] {
                    if let Some(value) = data.get(key).filter(|value| value.is_number()) {
                        metrics.insert(key.into(), value.clone());
                    }
                }
                let extra: Map<String, Value> = ["reasoning_tokens", "cache_write_tokens"]
                    .into_iter()
                    .filter_map(|key| {
                        let value = data.get(key).filter(|value| value.as_u64() > Some(0))?;
                        Some((key.to_string(), value.clone()))
                    })
                    .collect();
                if !extra.is_empty() {
                    metrics.insert("extra".into(), Value::Object(extra));
                }
                self.open_mut().metrics = Some(Value::Object(metrics));
                next_reply
            }
            "tool_start" => {
                let call = json!({
                    "tool_call_id": data.get("id").and_then(Value::as_str).unwrap_or(""),
                    "function_name": data.get("name").and_then(Value::as_str).unwrap_or(""),
                    "arguments": match data.get("arguments") {
                        Some(Value::Object(object)) => Value::Object(object.clone()),
                        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({"raw": text})),
                        _ => json!({}),
                    },
                });
                self.open_mut().tool_calls.push(call);
                false
            }
            "tool_end" => {
                let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                let raw = data.get("raw_output_path").and_then(Value::as_str);
                let content = data
                    .get("full_result")
                    .filter(|_| !self.child)
                    .or_else(|| data.get("result"))
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                let mut result = Map::new();
                result.insert("source_call_id".into(), json!(id));
                result.insert("content".into(), Value::String(content));
                if let Some(refs) = self.pending_refs.remove(id) {
                    result.insert("subagent_trajectory_ref".into(), Value::Array(refs));
                }
                let open = self.open_mut();
                // A result whose call was not announced still belongs to a call of this step.
                if !open.has_call(id) {
                    open.tool_calls.push(json!({
                        "tool_call_id": id,
                        "function_name": data.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": {},
                    }));
                }
                if let Some(raw) = raw {
                    open.raw_output_paths.insert(id.to_string(), json!(raw));
                }
                open.results.push(Value::Object(result));
                true
            }
            "compaction" => {
                self.close_open();
                let summary = data
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.push_step(json!({
                    "source": "system",
                    "message": summary,
                    "extra": {"compaction": data.clone()},
                }));
                true
            }
            "stream_retry" => {
                // The failed attempt's chunks are not the reply. A step whose reply has ended is the reply
                // before the call being retried: nothing of it is discarded.
                if let Some(open) = self.open.as_mut().filter(|open| !open.reply_ended()) {
                    open.message.clear();
                    open.reasoning.clear();
                }
                false
            }
            "subagent" => self.on_subagent(data),
            _ => false,
        }
    }

    /// Embeds a finished subagent's trajectory and refers to it from the result of the call that started it.
    fn on_subagent(&mut self, data: &Value) -> bool {
        let parent = data
            .get("parent_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let mut trajectory_id = format!("{}/{name}-{parent}", self.session_id);
        let mut n = 1;
        while self.subagent_ids.contains(&trajectory_id) {
            n += 1;
            trajectory_id = format!("{}/{name}-{parent}-{n}", self.session_id);
        }
        let Some(mut trajectory) = self.subagent_trajectory(data, &trajectory_id) else {
            return false;
        };
        // A trajectory the event carried may name itself: the reference uses its own name,
        // unless another of this run has it.
        match trajectory.get("trajectory_id").and_then(Value::as_str) {
            Some(own) if !self.subagent_ids.contains(own) => trajectory_id = own.to_string(),
            _ => trajectory["trajectory_id"] = json!(trajectory_id),
        }
        let child_session = trajectory
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut reference = json!({"trajectory_id": trajectory_id});
        if let Some(session) = child_session {
            reference["session_id"] = json!(session);
        }
        // The trajectory's own file: the reference resolves through it from the moment it is written.
        let file = self.subagent_folder.as_ref().map(|folder| {
            let safe: String = name
                .chars()
                .take(SUBAGENT_NAME_LIMIT)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("{folder}/{}-{safe}.json", self.subagents.len() + 1)
        });
        if let Some(file) = &file {
            reference["trajectory_path"] = json!(file);
        }
        let mut attached = false;
        if let Some(open) = self.open.as_mut() {
            if let Some(result) = open
                .results
                .iter_mut()
                .find(|result| result.get("source_call_id").and_then(Value::as_str) == Some(parent))
            {
                match result
                    .get_mut("subagent_trajectory_ref")
                    .and_then(Value::as_array_mut)
                {
                    Some(refs) => refs.push(reference.clone()),
                    None => result["subagent_trajectory_ref"] = json!([reference.clone()]),
                }
                attached = true;
            } else if open.has_call(parent) {
                self.pending_refs
                    .entry(parent.to_string())
                    .or_default()
                    .push(reference.clone());
                attached = true;
            }
        }
        if !attached {
            // The call's step is already written: keep the trajectory, with the call it belongs to.
            let extra = trajectory
                .as_object_mut()
                .expect("a trajectory is an object")
                .entry("extra")
                .or_insert_with(|| json!({}));
            if let Some(extra) = extra.as_object_mut() {
                extra.insert("parent_call_id".into(), json!(parent));
            }
        }
        self.subagent_ids.insert(trajectory_id);
        let encoded = encode(&trajectory);
        match file {
            Some(file) => {
                self.unwritten.push((self.subagents.len(), encoded));
                self.subagents.push(Embedded::File(file));
            }
            None => self.subagents.push(Embedded::Inline(encoded)),
        }
        true
    }

    /// The subagent's own ATIF object with `trajectory_id`: a `trajectory` the event carries, else one replayed from
    /// its `history` (the task is the first user message) and its own `events`.
    fn subagent_trajectory(&self, data: &Value, trajectory_id: &str) -> Option<Value> {
        if let Some(done) = data.get("trajectory").filter(|t| t.is_object()) {
            let mut done = done.clone();
            done.as_object_mut()
                .expect("checked to be an object")
                .entry("trajectory_id")
                .or_insert_with(|| json!(trajectory_id));
            return Some(done);
        }
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        // A subagent reported without its events is kept all the same: its task and its answer.
        let events: Vec<StreamEvent> = data
            .get("events")
            .and_then(|events| serde_json::from_value(events.clone()).ok())
            .unwrap_or_default();
        let history: Vec<ish_data_plane::types::ChatMessage> = data
            .get("history")
            .and_then(|h| serde_json::from_value(h.clone()).ok())
            .unwrap_or_default();
        let task = history
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.text())
            .unwrap_or_default();
        // The child belongs to the same run, so it shares the run's session id.
        let mut child = StepBuilder::new(&self.model, &self.session_id);
        child.child = true;
        // A replayed step's time is not known.
        child.clock = Clock::Unknown;
        child.push_step(json!({"source": "user", "message": task}));
        for event in &events {
            child.on_event(event);
        }
        child.close_open();
        let answer = data.get("content").and_then(Value::as_str).unwrap_or("");
        if child.finished == 1 && !answer.is_empty() {
            child
                .push_step(json!({"source": "agent", "model_name": self.model, "message": answer}));
        }
        let mut extra = json!({
            "stop_reason": data.get("stop_reason").cloned().unwrap_or(Value::Null),
            "subagent_name": name,
        });
        if let Some(content) = data.get("content") {
            extra["content"] = content.clone();
        }
        child.document(Some(trajectory_id), json!({"extra": extra}))
    }

    /// The whole document of a builder that writes no file (all it embeds is inline).
    fn document(&mut self, trajectory_id: Option<&str>, final_metrics: Value) -> Option<Value> {
        self.close_open();
        let mut text = self.head(trajectory_id).into_bytes();
        text.extend_from_slice(self.committed.join(",").as_bytes());
        self.tail(Some(final_metrics))
            .write(&mut text, Path::new(""))
            .ok()?;
        serde_json::from_slice(&text).ok()
    }
}

/// Where a file's finished steps end, and how many it holds.
#[derive(Clone, Copy)]
struct Written {
    steps: usize,
    offset: u64,
}

/// Writes the trajectory file: the finished steps once to each of the three files, the rest (the tail) each time.
struct FileSink {
    path: PathBuf,
    spare: PathBuf,
    previous: PathBuf,
    replaced: PathBuf,
    /// What the resting file holds, when it is known to be a finished earlier trajectory file.
    previous_state: Option<Written>,
    /// What the trajectory file holds, when it was written by this sink.
    live: Option<Written>,
    /// What the spare holds, when it is known to be a finished earlier trajectory file.
    spare_state: Option<Written>,
    /// Encoded finished steps one of the files still lacks, with their index.
    pending: VecDeque<(usize, String)>,
    /// Finished steps handed to the sink.
    steps: usize,
    /// Bytes written to the files so far.
    bytes_written: u64,
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

impl FileSink {
    fn new(path: PathBuf) -> Self {
        Self {
            spare: sibling(&path, SPARE_SUFFIX),
            previous: sibling(&path, PREVIOUS_SUFFIX),
            replaced: sibling(&path, REPLACED_SUFFIX),
            previous_state: None,
            path,
            live: None,
            spare_state: None,
            pending: VecDeque::new(),
            steps: 0,
            bytes_written: 0,
        }
    }

    /// Writes the document `head` + finished steps + `tail`, `committed` being the steps finished since the last
    /// write. The trajectory file is replaced by a rename, so it is whole at every moment.
    fn publish(
        &mut self,
        head: &str,
        committed: Vec<String>,
        tail: &Tail<'_>,
    ) -> Result<(), String> {
        for step in committed {
            self.pending.push_back((self.steps, step));
            self.steps += 1;
        }
        let written = match self.update_spare(head, tail) {
            Ok(written) => written,
            Err(_) => {
                // Start the spare again from the trajectory file.
                self.spare_state = None;
                self.update_spare(head, tail)?
            }
        };
        self.swap(written)?;
        self.trim();
        Ok(())
    }

    /// Brings the spare up to date: from what it holds when that is known, else copied from the trajectory file.
    fn update_spare(&mut self, head: &str, tail: &Tail<'_>) -> Result<Written, String> {
        let folder = self.path.parent().map(PathBuf::from).unwrap_or_default();
        let spare = self.spare.clone();
        let error = |e: std::io::Error| format!("could not write {}: {e}", spare.display());
        let (mut file, from) = match self.spare_state {
            Some(state) => {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.spare)
                    .map_err(error)?;
                file.set_len(state.offset).map_err(error)?;
                file.seek(SeekFrom::Start(state.offset)).map_err(error)?;
                (file, state)
            }
            None => {
                let mut file = create_new_file(&self.spare).map_err(error)?;
                let from = match self.live {
                    Some(live) => {
                        let source = std::fs::File::open(&self.path)
                            .map_err(|e| format!("could not read {}: {e}", self.path.display()))?;
                        let copied = std::io::copy(&mut source.take(live.offset), &mut file)
                            .map_err(error)?;
                        if copied != live.offset {
                            return Err(format!("{} is shorter than written", self.path.display()));
                        }
                        self.bytes_written += copied;
                        live
                    }
                    None => {
                        file.write_all(head.as_bytes()).map_err(error)?;
                        self.bytes_written += head.len() as u64;
                        Written {
                            steps: 0,
                            offset: head.len() as u64,
                        }
                    }
                };
                (file, from)
            }
        };
        let mut buffer = std::io::BufWriter::new(&mut file);
        let mut offset = from.offset;
        for (index, step) in self
            .pending
            .iter()
            .filter(|(index, _)| *index >= from.steps)
        {
            if *index > 0 {
                buffer.write_all(b",").map_err(error)?;
                offset += 1;
            }
            buffer.write_all(step.as_bytes()).map_err(error)?;
            offset += step.len() as u64;
        }
        let tail_bytes = tail.write(&mut buffer, &folder).map_err(error)?;
        buffer.flush().map_err(error)?;
        drop(buffer);
        self.bytes_written += offset - from.offset + tail_bytes;
        Ok(Written {
            steps: self.steps,
            offset,
        })
    }

    /// Renames the spare over the trajectory file. The file it replaces rests, and the one that
    /// rested becomes the spare.
    fn swap(&mut self, written: Written) -> Result<(), String> {
        let mut linked = false;
        if self.live.is_some() {
            let _ = std::fs::remove_file(&self.replaced);
            linked = std::fs::hard_link(&self.path, &self.replaced).is_ok();
        }
        if let Err(e) = ish_data_plane::paths::replace_file(&self.spare, &self.path) {
            self.spare_state = None;
            if linked {
                let _ = std::fs::remove_file(&self.replaced);
            }
            return Err(format!("could not replace {}: {e}", self.path.display()));
        }
        let old_live = self.live.replace(written);
        self.spare_state = None;
        let rested = self.previous_state.take();
        if rested.is_some() && std::fs::rename(&self.previous, &self.spare).is_ok() {
            self.spare_state = rested;
        }
        if linked && std::fs::rename(&self.replaced, &self.previous).is_ok() {
            self.previous_state = old_live;
        }
        Ok(())
    }

    /// Forgets the steps every one of the files holds.
    fn trim(&mut self) {
        let held = self.live.map_or(0, |live| {
            [self.spare_state, self.previous_state]
                .into_iter()
                .flatten()
                .fold(live.steps, |held, other| held.min(other.steps))
        });
        while self.pending.front().is_some_and(|(index, _)| *index < held) {
            self.pending.pop_front();
        }
    }

    /// Removes the spare (the trajectory file is complete).
    fn remove_spare(&mut self) {
        let _ = std::fs::remove_file(&self.spare);
        let _ = std::fs::remove_file(&self.previous);
        let _ = std::fs::remove_file(&self.replaced);
        self.spare_state = None;
        self.previous_state = None;
    }
}

/// A new file at `path`, so it gets the umask's mode and this process's owner. A file left there (by a run that
/// died) is removed first.
fn create_new_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

pub struct TrajectoryWriter {
    builder: StepBuilder,
    sink: FileSink,
    head: String,
    /// The first error of a write since [`TrajectoryWriter::take_write_error`] was last called.
    write_error: Option<String>,
}

impl TrajectoryWriter {
    pub fn new(path: impl Into<PathBuf>, model: &str, session_id: &str) -> Self {
        let path = path.into();
        let mut builder = StepBuilder::new(model, session_id);
        builder.subagent_folder = path
            .file_name()
            .map(|name| format!("{}{SUBAGENTS_SUFFIX}", name.to_string_lossy()))
            // A link or a file in the folder's place: nothing is written through it, and the
            // subagent trajectories stay in the document.
            .filter(|folder| {
                let folder = path.parent().unwrap_or(Path::new("")).join(folder);
                match std::fs::symlink_metadata(folder) {
                    Ok(found) => found.is_dir(),
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                }
            });
        let head = builder.head(None);
        Self {
            builder,
            sink: FileSink::new(path),
            head,
            write_error: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.sink.path
    }

    /// Records the task as the first (user) step and writes the file.
    pub fn begin(&mut self, task: &str) -> Result<(), String> {
        self.remove_earlier_subagent_files();
        self.builder
            .push_step(json!({"source": "user", "message": task}));
        self.write(None)
    }

    /// The folder the subagent files are named from: the trajectory file's.
    fn subagent_base(&self) -> PathBuf {
        self.sink
            .path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default()
    }

    /// Removes the subagent trajectory files an earlier run left for a trajectory at this path (the files this
    /// writer names: `<number>-<name>.json`), so none is taken for this run's.
    fn remove_earlier_subagent_files(&self) {
        let Some(folder) = self.builder.subagent_folder.as_ref().map(|folder| {
            let mut path = self
                .sink
                .path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_default();
            path.push(folder);
            path
        }) else {
            return;
        };
        // A link there is someone's way to another folder: nothing is deleted through it.
        if !std::fs::symlink_metadata(&folder).is_ok_and(|found| found.is_dir()) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let numbered = name
                .split_once('-')
                .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if numbered && name.ends_with(".json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&folder);
    }

    fn write(&mut self, final_metrics: Option<Value>) -> Result<(), String> {
        let committed = self.builder.take_committed();
        let tail = self.builder.tail(final_metrics);
        self.sink.publish(&self.head, committed, &tail)
    }

    /// Feeds one run event. Writes the file after each tool result and each finished step.
    pub fn on_event(&mut self, event: &StreamEvent) {
        if self.builder.on_event(event) {
            // A subagent's file is there before the document refers to it.
            for (place, content) in std::mem::take(&mut self.builder.unwritten) {
                let Embedded::File(file) = &self.builder.subagents[place] else {
                    continue;
                };
                let mut path = self.subagent_base();
                path.extend(file.split('/'));
                // A link put there since the run began is not written through either.
                let linked = path.parent().is_some_and(|folder| {
                    std::fs::symlink_metadata(folder).is_ok_and(|found| !found.is_dir())
                });
                let written = if linked {
                    Err(format!("{} is not a folder", path.display()))
                } else {
                    write_atomic(&path, content.as_bytes())
                };
                if let Err(error) = written {
                    self.write_error.get_or_insert(error);
                    // No file to embed it from later: it is kept.
                    self.builder.subagents[place] = Embedded::Inline(content);
                }
            }
            if let Err(error) = self.write(None) {
                self.write_error.get_or_insert(error);
            }
        }
    }

    /// The first error of a write since the last call, if any.
    pub fn take_write_error(&mut self) -> Option<String> {
        self.write_error.take()
    }

    /// Completes the in-progress step and writes the file with the run's final metrics.
    pub fn finish(&mut self, final_metrics: Value) -> Result<(), String> {
        self.builder.close_open();
        // A file that is no longer there is not embedded; the rest of the document still is.
        let base = self.subagent_base();
        let write_error = &mut self.write_error;
        self.builder.subagents.retain(|embedded| match embedded {
            Embedded::File(file) if !base.join(file).is_file() => {
                write_error.get_or_insert(format!("the subagent trajectory {file} is gone"));
                false
            }
            _ => true,
        });
        let result = self.write(Some(final_metrics));
        if result.is_ok() {
            self.sink.remove_spare();
        }
        result
    }
}

/// Writes `bytes` to `path` through a temp file in the same folder and a rename. The file is output
/// the user asked for at a path they chose: it gets the process umask's default mode (0644 under umask
/// 022), as any command-line tool's output does, so a runner reading it as another user can. Folders
/// are created with default modes too; an existing folder is left as it is.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    // A temp file of this call's own, removed again when it cannot take the place of `path`.
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp-");
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = parent.unwrap_or(Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(&name)
        .make_in(parent, |temp| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temp)
        })
        .map_err(|e| {
            format!(
                "could not create a temporary file beside {}: {e}",
                path.display()
            )
        })?;
    temp.as_file_mut()
        .write_all(bytes)
        .map_err(|e| format!("could not write {}: {e}", temp.path().display()))?;
    // Closed first: Windows renames no open file.
    let temp = temp.into_temp_path();
    ish_data_plane::paths::replace_file(&temp, path)
        .map_err(|e| format!("could not replace {}: {e}", path.display()))
}

fn count(run: &Value, key: &str) -> u64 {
    run.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// The `final_metrics` of a run from its result (`agent.run`'s response, or what a failed run's events counted).
pub fn final_metrics(run: &Value, stop_reason: &str, tool_calls: u64) -> Value {
    json!({
        "total_prompt_tokens": count(run, "prompt_tokens"),
        "total_completion_tokens": count(run, "completion_tokens"),
        "total_cached_tokens": run.get("cached_tokens").and_then(Value::as_u64).unwrap_or_else(|| {
            run.get("model_usages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|usage| count(usage, "cached_prompt_tokens"))
                .sum()
        }),
        "total_cost_usd": run.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
        "extra": {"stop_reason": stop_reason, "tool_calls": tool_calls},
    })
}

/// The trajectory of a finished run, from its result (`AgentResult` as JSON): the messages of its `history` as steps,
/// its totals as the final metrics. `model` names the model where the result does not.
///
/// It holds what the result holds: a tool result as the model saw it, no times, and after a compaction the summary
/// in place of the turns it removed. Each reply gets its own metrics when the result has one usage per reply.
pub fn run_trajectory(result: &Value, model: Option<&str>) -> Result<Value, String> {
    let history: Vec<ChatMessage> = match result.get("history") {
        Some(history @ Value::Array(_)) => serde_json::from_value(history.clone())
            .map_err(|error| format!("result.history is not a list of messages: {error}"))?,
        _ => return Err("result has no history: pass the whole result of the run".into()),
    };
    let usages = result
        .get("model_usages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let model = usages
        .iter()
        .rev()
        .find_map(|usage| usage.get("model").and_then(Value::as_str))
        .or(model)
        .unwrap_or("");
    let session = result.get("trace_id").and_then(Value::as_str).unwrap_or("");
    let mut builder = StepBuilder::new(model, session);
    builder.clock = Clock::Unknown;
    let replies = history.iter().filter(|m| m.role == "assistant").count();
    let mut metrics = usages.iter().filter(|_| usages.len() == replies);
    for message in &history {
        let text = parts_note(&message.content);
        match message.role.as_str() {
            "assistant" => {
                builder.close_open();
                let reasoning: String = message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        MessagePart::Reasoning { text, .. } => text.as_deref(),
                        _ => None,
                    })
                    .collect();
                builder.feed("reasoning", json!(reasoning));
                builder.feed("token", json!(text));
                if let Some(usage) = metrics.next() {
                    builder.feed("usage", usage_event(usage));
                }
                for call in message.tool_calls.iter().flatten() {
                    builder.feed(
                        "tool_start",
                        json!({"id": call.id, "name": call.name, "arguments": call.arguments}),
                    );
                }
            }
            "tool" => builder.feed(
                "tool_end",
                json!({"id": message.tool_call_id, "name": message.name, "result": text}),
            ),
            role => {
                builder.close_open();
                if crate::compaction::is_compaction_message(message) {
                    builder.push_step(json!({
                        "source": "system", "message": text, "extra": {"compaction": {}},
                    }));
                } else {
                    let source = if role == "system" { "system" } else { "user" };
                    builder.push_step(json!({"source": source, "message": text}));
                }
            }
        }
    }
    // The answer of a run whose history ends before it (an artifact check, a budget stop).
    let answer = result.get("content").and_then(Value::as_str).unwrap_or("");
    let answered = history
        .iter()
        .rfind(|message| message.role == "assistant")
        .is_some_and(|message| message.text() == answer);
    builder.close_open();
    if !answer.is_empty() && !answered {
        builder.push_step(json!({"source": "agent", "model_name": model, "message": answer}));
    }
    let metrics = final_metrics(
        result,
        result
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn"),
        count(result, "tool_calls_count"),
    );
    builder
        .document(None, metrics)
        .ok_or_else(|| "the trajectory could not be built".into())
}

/// A `model_usages` entry of a result as the `usage` event carries it.
fn usage_event(usage: &Value) -> Value {
    let mut event = usage.clone();
    if let Some(event) = event.as_object_mut() {
        for (from, to) in [
            ("cached_prompt_tokens", "cached_tokens"),
            ("estimated_cost_usd", "cost_usd"),
        ] {
            if let Some(value) = event.remove(from) {
                event.entry(to).or_insert(value);
            }
        }
    }
    event
}

/// The text of a message, with a note in place of each image.
fn parts_note(parts: &[MessagePart]) -> String {
    let mut out = String::new();
    for part in parts {
        match part {
            MessagePart::Text { text } => out.push_str(text),
            MessagePart::Image { media_type, .. } => out.push_str(&image_note(media_type)),
            MessagePart::Reasoning { .. } => {}
        }
    }
    out
}

fn image_note(media_type: &str) -> String {
    format!("[image: {media_type}]")
}

/// Builds the trajectory of a session from its event log, one event at a time and in order.
///
/// Each turn's prompt is a user step. A subagent's events are in the log under the call that ran it
/// (`parent_tool_call_id`); its `subagent` event makes its trajectory of them.
pub struct SessionTrajectory {
    builder: StepBuilder,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    cost_usd: f64,
    /// The usage of the turn in progress, which its result replaces.
    turn: [u64; 3],
    turn_cost: f64,
    tool_calls: u64,
    turn_tool_calls: u64,
    stop_reason: Value,
    /// The events of the subagent runs that have not ended, by the call each one runs under.
    running: HashMap<String, Vec<StreamEvent>>,
    /// The arguments of the calls that have not ended, by the call each was made under and its id.
    calls: HashMap<(Option<String>, String), Value>,
}

impl SessionTrajectory {
    pub fn new(session_id: &str, model: &str) -> Self {
        Self {
            builder: StepBuilder::new(model, session_id),
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
            cost_usd: 0.0,
            turn: [0; 3],
            turn_cost: 0.0,
            tool_calls: 0,
            turn_tool_calls: 0,
            stop_reason: Value::Null,
            running: HashMap::new(),
            calls: HashMap::new(),
        }
    }

    pub fn push(&mut self, event: &CoreEvent) {
        let ended = (event.kind == kind::SUBAGENT).then(|| self.subagent_run(&event.payload));
        self.note_call(event);
        if let Some(call) = &event.parent_tool_call_id {
            let part = ended.unwrap_or_else(|| StreamEvent {
                event_type: event.kind.clone(),
                data: event.payload.clone(),
                ..Default::default()
            });
            self.running.entry(call.clone()).or_default().push(part);
            return;
        }
        self.builder.clock = chrono::DateTime::from_timestamp_millis(event.time_ms)
            .map(|time| Clock::At(time.to_rfc3339_opts(SecondsFormat::Millis, true)))
            .unwrap_or(Clock::Unknown);
        match event.kind.as_str() {
            kind::TURN_START => {
                self.builder.close_open();
                let parts: Vec<ContentPart> = event
                    .payload
                    .get("prompt")
                    .and_then(|prompt| serde_json::from_value(prompt.clone()).ok())
                    .unwrap_or_default();
                let text: Vec<String> = parts
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Image { mime_type, .. } => Some(image_note(mime_type)),
                        other => other.model_text(),
                    })
                    .collect();
                self.builder
                    .push_step(json!({"source": "user", "message": text.join("\n\n")}));
            }
            kind::CONFIG_CHANGED => {
                if event.payload_str("key") == Some("model") {
                    if let Some(model) = event.payload_str("value") {
                        self.builder.close_open();
                        self.builder.model = model.to_string();
                    }
                }
            }
            kind::TURN_END => {
                // every call has had its end: nothing of the turn is left to place
                self.running.clear();
                self.calls.clear();
                self.end_turn(&event.payload)
            }
            kind::SUBAGENT => {
                if let Some(run) = ended {
                    self.builder.on_event(&run);
                }
            }
            name => {
                if name == kind::USAGE {
                    for (total, key) in self.turn.iter_mut().zip([
                        "prompt_tokens",
                        "completion_tokens",
                        "cached_tokens",
                    ]) {
                        *total += count(&event.payload, key);
                    }
                    self.turn_cost += event.payload["cost_usd"].as_f64().unwrap_or(0.0);
                }
                self.turn_tool_calls += u64::from(name == kind::TOOL_END);
                self.builder.on_event(&StreamEvent {
                    event_type: name.to_string(),
                    data: event.payload.clone(),
                    ..Default::default()
                });
            }
        }
    }

    /// Keep the arguments of each call, and at the end of one whose subagent run failed or was
    /// cancelled, which has no `subagent` event, place what the run did.
    fn note_call(&mut self, event: &CoreEvent) {
        if event.kind != kind::TOOL_START && event.kind != kind::TOOL_END {
            return;
        }
        let at = event.parent_tool_call_id.clone();
        let id = event.payload_str("id").unwrap_or_default().to_string();
        if event.kind == kind::TOOL_START {
            self.calls
                .insert((at, id), event.payload["arguments"].clone());
            return;
        }
        let Some(arguments) = self.calls.remove(&(at.clone(), id.clone())) else {
            return;
        };
        let ran = matches!(event.payload_str("status"), None | Some("completed"));
        if ran || at.as_deref() == Some(id.as_str()) || !self.running.contains_key(&id) {
            return;
        }
        let task = crate::subagents::normalize_task_arguments(&arguments).ok();
        let name = task
            .as_ref()
            .map(|task| task.subagent_name.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| event.payload_str("name"));
        let stop_reason = match event.payload_str("status") {
            Some("cancelled") => "cancelled",
            _ => "error",
        };
        let run = self.subagent_run(&json!({
            "tool_call_id": id,
            "name": name,
            "task": task.as_ref().map(|task| task.prompt.as_str()),
            "content": event.payload["result"],
            "stop_reason": stop_reason,
        }));
        match at {
            Some(outer) => self.running.entry(outer).or_default().push(run),
            None => {
                self.builder.on_event(&run);
            }
        }
    }

    /// The `subagent` event of a session as [`StepBuilder`] reads one: with its task and its events.
    fn subagent_run(&mut self, payload: &Value) -> StreamEvent {
        let call = payload["tool_call_id"].as_str().unwrap_or_default();
        let mut events = self.running.remove(call).unwrap_or_default();
        for compaction in payload["compactions"].as_array().into_iter().flatten() {
            let after = compaction["after_tool_calls"].as_u64().unwrap_or(0);
            let (mut ended, mut at) = (0, 0);
            while at < events.len() && ended < after {
                ended += u64::from(events[at].event_type == kind::TOOL_END);
                at += 1;
            }
            // past what the last of these calls' replies said, and compactions already placed
            while at < events.len() && events[at].event_type == kind::COMPACTION {
                at += 1;
            }
            let mut data = compaction.clone();
            if let Some(members) = data.as_object_mut() {
                members.remove("after_tool_calls");
            }
            events.insert(
                at,
                StreamEvent {
                    event_type: kind::COMPACTION.to_string(),
                    data,
                    ..Default::default()
                },
            );
        }
        StreamEvent {
            event_type: kind::SUBAGENT.to_string(),
            data: json!({
                "parent_call_id": call,
                "name": payload["name"],
                "content": payload["content"],
                "stop_reason": payload["stop_reason"],
                "history": [ChatMessage::user(payload["task"].as_str().unwrap_or_default())],
                "events": events,
            }),
            ..Default::default()
        }
    }

    fn end_turn(&mut self, payload: &Value) {
        self.builder.close_open();
        self.stop_reason = payload.get("stop_reason").cloned().unwrap_or(Value::Null);
        let result = &payload["result"];
        // The result counts what no event does (a compaction's summary, a failed attempt).
        if result.get("prompt_tokens").is_some() {
            let totals = final_metrics(result, "", 0);
            self.turn = [
                count(&totals, "total_prompt_tokens"),
                count(&totals, "total_completion_tokens"),
                count(&totals, "total_cached_tokens"),
            ];
            self.turn_cost = totals["total_cost_usd"].as_f64().unwrap_or(0.0);
        }
        self.settle_turn();
    }

    fn settle_turn(&mut self) {
        let [prompt, completion, cached] = std::mem::take(&mut self.turn);
        self.prompt_tokens += prompt;
        self.completion_tokens += completion;
        self.cached_tokens += cached;
        self.cost_usd += std::mem::take(&mut self.turn_cost);
        self.tool_calls += std::mem::take(&mut self.turn_tool_calls);
    }

    /// The trajectory of the events so far: the latest turn's stop reason and the session's totals.
    pub fn finish(mut self) -> Result<Value, String> {
        self.settle_turn();
        let metrics = json!({
            "total_prompt_tokens": self.prompt_tokens,
            "total_completion_tokens": self.completion_tokens,
            "total_cached_tokens": self.cached_tokens,
            "total_cost_usd": self.cost_usd,
            "extra": {"stop_reason": self.stop_reason, "tool_calls": self.tool_calls},
        });
        self.builder
            .document(None, metrics)
            .ok_or_else(|| "the trajectory could not be built".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, data: Value) -> StreamEvent {
        StreamEvent {
            event_type: kind.into(),
            data,
            ..Default::default()
        }
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// A folder of the test's own under the temp folder, removed when dropped.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("ish-atif-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The subagent trajectory in the file a result refers to (a path from the trajectory file's folder).
    fn filed(folder: &Path, result: &Value) -> Value {
        let file = result["subagent_trajectory_ref"][0]["trajectory_path"]
            .as_str()
            .expect("a trajectory_path reference");
        read(&folder.join(file))
    }

    /// The embedded subagent trajectory a result refers to.
    fn referenced<'a>(doc: &'a Value, result: &Value) -> &'a Value {
        let id = result["subagent_trajectory_ref"][0]["trajectory_id"]
            .as_str()
            .expect("a trajectory_id reference");
        doc["subagent_trajectories"]
            .as_array()
            .expect("subagent_trajectories")
            .iter()
            .find(|t| t["trajectory_id"] == id)
            .expect("the referenced trajectory is embedded")
    }

    #[test]
    fn calls_that_write_one_file_at_once_do_not_get_in_each_others_way() {
        let root = Scratch::new("at-once");
        let path = root.0.join("result.json");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..200 {
                        write_atomic(path, &[b'0' + thread; 512]).unwrap();
                    }
                });
            }
        });
        // One call's bytes as a whole, and nothing beside them.
        let kept = std::fs::read(&path).unwrap();
        assert_eq!(
            (kept.len(), kept.iter().all(|b| *b == kept[0])),
            (512, true)
        );
        assert_eq!(std::fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn a_write_that_cannot_take_the_files_place_leaves_nothing_behind() {
        let root = Scratch::new("no-place");
        let path = root.0.join("result.json");
        std::fs::create_dir_all(path.join("held")).unwrap();
        let error = write_atomic(&path, b"{}").unwrap_err();
        assert!(error.starts_with("could not replace"), "{error}");
        assert_eq!(std::fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_trajectory_file_follows_the_umask_and_is_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let root = Scratch::new("mode");
        let root = &root.0;
        // the mode a new file gets under this process's umask
        let probe = root.join("probe");
        std::fs::write(&probe, b"").unwrap();
        let expected = mode(&probe);
        // a folder the user made keeps its mode
        let shared = root.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o750)).unwrap();
        let path = shared.join("trajectory.json");
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(mode(&path), expected);
        assert_eq!(mode(&shared), 0o750);
        // a file that was there is replaced by a new one (rename: a new inode), not rewritten
        // in place, and with the umask's mode rather than its own
        use std::os::unix::fs::MetadataExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();
        write_atomic(&path, b"{\"a\":1}").unwrap();
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), before);
        assert_eq!(mode(&path), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":1}");
        // a temp file left by a run that died is not written into: each call makes its own
        let mut stale = path.as_os_str().to_owned();
        stale.push(format!(".tmp-{}", std::process::id()));
        std::fs::write(&stale, b"old").unwrap();
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(mode(&path), expected);
        assert_eq!(std::fs::read_to_string(&stale).unwrap(), "old");
        std::fs::remove_file(&stale).unwrap();
        // missing folders are created with default modes
        let created = root.join("new").join("logs");
        write_atomic(&created.join("trajectory.json"), b"{}").unwrap();
        let probe_dir = root.join("probe_dir");
        std::fs::create_dir(&probe_dir).unwrap();
        assert_eq!(mode(&created), mode(&probe_dir));
        // the trajectory writer's file, and a spare a run that died left with other modes, get the umask's mode
        let trajectory = root.join("t.json");
        std::fs::write(sibling(&trajectory, SPARE_SUFFIX), b"old").unwrap();
        std::fs::set_permissions(
            sibling(&trajectory, SPARE_SUFFIX),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let mut w = TrajectoryWriter::new(&trajectory, "m", "s");
        w.begin("t").unwrap();
        assert_eq!(mode(&trajectory), expected);
        w.on_event(&event(
            "tool_start",
            json!({"id":"1","name":"bash","arguments":{}}),
        ));
        w.on_event(&event("tool_end", json!({"id":"1","result":"ok"})));
        assert_eq!(mode(&trajectory), expected);
        w.finish(json!({})).unwrap();
        assert_eq!(mode(&trajectory), expected);
    }

    #[test]
    fn steps_carry_full_arguments_results_reasoning_and_nesting() {
        let dir = Scratch::new("full");
        let path = dir.0.join("trajectory.json");
        let stored = dir.0.join("c1.out");
        let big = "x".repeat(1_000_000);
        let stored = stored.to_string_lossy().into_owned();
        let mut w = TrajectoryWriter::new(&path, "m", "s1");
        w.begin("fix it").unwrap();
        w.on_event(&event("reasoning", json!("think")));
        w.on_event(&event(
            "tool_start",
            json!({"id":"c1","name":"bash","arguments":{"command":"ls"}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({"parent_call_id":"c1","trajectory":{"schema_version":SCHEMA_VERSION,"session_id":"sub","agent":{"name":"ish","version":"0"},"steps":[{"step_id":1,"source":"user","message":"x"}]}}),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"id":"c1","result":"capped","full_result":big,"raw_output_path":stored}),
        ));
        w.on_event(&event("compaction", json!({"summary":"short"})));
        w.on_event(&event("token", json!("done")));
        w.finish(json!({"total_prompt_tokens": 1})).unwrap();
        let doc = read(&path);
        assert_eq!(doc["schema_version"], "ATIF-v1.7");
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0]["source"], "user");
        assert_eq!(steps[1]["reasoning_content"], "think");
        assert_eq!(steps[1]["tool_calls"][0]["arguments"]["command"], "ls");
        // The whole output the event carries, not the capped inline result.
        assert_eq!(
            steps[1]["observation"]["results"][0]["content"]
                .as_str()
                .unwrap(),
            big
        );
        assert_eq!(steps[1]["extra"]["raw_output_path"], json!(stored));
        let nested = referenced(&doc, &steps[1]["observation"]["results"][0]);
        assert_eq!(nested["session_id"], "sub");
        assert_eq!(nested["trajectory_id"], "s1/subagent-c1");
        assert_eq!(steps[2]["source"], "system");
        assert_eq!(steps[2]["message"], "short");
        assert_eq!(steps[3]["message"], "done");
        assert_eq!(doc["final_metrics"]["total_steps"], 4);
        // The spare is removed once the trajectory is complete.
        let names: Vec<String> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n.contains(".ish-")), "{names:?}");
    }

    /// The core leaves `full_result` out of an event when it may not or cannot send it: the step then holds what the
    /// model saw and names the file, whose text (perhaps with a secret in it) never reaches the trajectory.
    #[test]
    fn an_output_the_event_does_not_carry_is_named_and_not_read() {
        let dir = Scratch::new("limit");
        let stored = dir.0.join("held.out");
        std::fs::write(&stored, "sk-held-back-value").unwrap();
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        for (id, full) in [("1", None), ("2", Some("the whole output"))] {
            w.on_event(&event(
                "tool_start",
                json!({"id":id,"name":"bash","arguments":{}}),
            ));
            let mut end = json!({"id":id,"result":"the view the model saw","raw_output_path":stored.to_string_lossy()});
            if let Some(full) = full {
                end["full_result"] = json!(full);
            }
            w.on_event(&event("tool_end", end));
        }
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let results = &doc["steps"][1]["observation"]["results"];
        assert_eq!(results[0]["content"], "the view the model saw");
        assert_eq!(results[1]["content"], "the whole output");
        assert_eq!(
            doc["steps"][1]["extra"]["raw_output_paths"]["1"],
            json!(stored.to_string_lossy())
        );
        assert!(!doc.to_string().contains("sk-held-back-value"));
    }

    #[test]
    fn one_reply_with_several_tool_calls_is_one_step() {
        let dir = Scratch::new("reply");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        // First reply: text and two calls.
        w.on_event(&event("token", json!("two commands")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 10, "completion_tokens": 2}),
        ));
        for id in ["c1", "c2"] {
            w.on_event(&event(
                "tool_start",
                json!({"id":id,"name":"bash","arguments":{}}),
            ));
            w.on_event(&event(
                "tool_end",
                json!({"id":id,"result":format!("out {id}")}),
            ));
            // Written after each result, with the results so far.
            let doc = read(&path);
            assert_eq!(doc["steps"].as_array().unwrap().len(), 2);
        }
        // Second reply: no text, one call.
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 20, "completion_tokens": 3}),
        ));
        w.on_event(&event(
            "tool_start",
            json!({"id":"c3","name":"bash","arguments":{}}),
        ));
        w.on_event(&event("tool_end", json!({"id":"c3","result":"out c3"})));
        // Third reply: the answer.
        w.on_event(&event("token", json!("done")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 30, "completion_tokens": 4}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4, "{steps:#?}");
        let ids = |step: &Value| -> Vec<String> {
            step["tool_calls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["tool_call_id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(steps[1]["message"], "two commands");
        assert_eq!(ids(&steps[1]), ["c1", "c2"]);
        assert_eq!(steps[1]["observation"]["results"][1]["content"], "out c2");
        assert_eq!(steps[1]["metrics"]["prompt_tokens"], 10);
        assert_eq!(ids(&steps[2]), ["c3"]);
        assert_eq!(steps[2]["metrics"]["prompt_tokens"], 20);
        assert_eq!(steps[3]["message"], "done");
        assert_eq!(steps[3]["metrics"]["prompt_tokens"], 30);
        assert_eq!(doc["final_metrics"]["total_steps"], 4);
    }

    #[test]
    fn line_separators_are_escaped_and_decode_back() {
        let dir = Scratch::new("ls");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        let text = "a\u{2028}b\u{2029}c\u{FFFD}d";
        w.on_event(&event(
            "tool_start",
            json!({"id":"1","name":"bash","arguments":{}}),
        ));
        w.on_event(&event("tool_end", json!({"id":"1","result":text})));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains('\u{2028}') && !raw.contains('\u{2029}'));
        assert!(raw.contains("\\u2028") && raw.contains("\\u2029"));
        assert_eq!(
            read(&path)["steps"][1]["observation"]["results"][0]["content"],
            text
        );
    }

    #[test]
    fn killed_mid_step_leaves_a_parseable_prefix_with_every_finished_call() {
        let dir = Scratch::new("kill");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"id":"1","name":"bash","arguments":{}}),
        ));
        w.on_event(&event("tool_end", json!({"id":"1","result":"ok"})));
        w.on_event(&event(
            "tool_start",
            json!({"id":"2","name":"bash","arguments":{}}),
        ));
        // process killed here: the second call has no result yet.
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[1]["observation"]["results"][0]["content"], "ok");
        assert!(doc.get("final_metrics").is_none());
        assert!(!dir.0.read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
    }

    #[test]
    fn each_write_costs_what_changed_and_leaves_a_whole_file() {
        let dir = Scratch::new("incremental");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        let output = "z".repeat(10_000);
        let mut costs = Vec::new();
        for n in 0..60 {
            let before = w.sink.bytes_written;
            w.on_event(&event("token", json!(format!("reply {n}"))));
            let id = format!("c{n}");
            w.on_event(&event(
                "tool_start",
                json!({"id":id,"name":"bash","arguments":{}}),
            ));
            w.on_event(&event("tool_end", json!({"id":id,"result":output})));
            costs.push(w.sink.bytes_written - before);
            // Whole after every write, with every finished step.
            let doc = read(&path);
            assert_eq!(doc["steps"].as_array().unwrap().len(), n + 2);
        }
        w.finish(json!({})).unwrap();
        assert_eq!(read(&path)["steps"].as_array().unwrap().len(), 61);
        // The file grows by ~10 KB a step; a write's cost does not grow with it.
        let file_size = std::fs::metadata(&path).unwrap().len();
        assert!(file_size > 600_000, "{file_size}");
        let first = costs[5];
        let last = *costs.last().unwrap();
        assert!(
            last < first * 2 && last < 100_000,
            "write cost grew with the file: first {first}, last {last}"
        );
        // Finished steps are not kept in memory.
        assert!(w.sink.pending.len() <= 2, "{}", w.sink.pending.len());
    }

    #[test]
    fn a_lost_spare_is_rebuilt_from_the_trajectory_file() {
        let dir = Scratch::new("rebuild");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        for n in 0..3 {
            let id = format!("c{n}");
            w.on_event(&event("token", json!("r")));
            w.on_event(&event(
                "tool_start",
                json!({"id":id,"name":"bash","arguments":{}}),
            ));
            w.on_event(&event("tool_end", json!({"id":id,"result":"o"})));
            let _ = std::fs::remove_file(sibling(&path, SPARE_SUFFIX));
        }
        w.finish(json!({})).unwrap();
        assert!(w.take_write_error().is_none());
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        for (index, step) in steps.iter().enumerate() {
            assert_eq!(step["step_id"], index + 1);
        }
    }

    #[test]
    fn a_failed_write_is_reported_once() {
        let dir = Scratch::new("error");
        let path = dir.0.join("t.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s");
        w.begin("t").unwrap();
        // The trajectory's folder is replaced by a file: no write can succeed.
        std::fs::remove_dir_all(&dir.0).unwrap();
        std::fs::write(&dir.0, b"not a folder").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"id":"1","name":"bash","arguments":{}}),
        ));
        w.on_event(&event("tool_end", json!({"id":"1","result":"o"})));
        assert!(w.take_write_error().is_some());
        assert!(w.take_write_error().is_none());
        assert!(w.finish(json!({})).is_err());
        std::fs::remove_file(&dir.0).unwrap();
    }

    #[test]
    fn a_subagent_reference_names_an_embedded_trajectory_by_id() {
        let dir = Scratch::new("sub");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s2");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {"prompt": "p"}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "child result", "stop_reason": "end_turn",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [
                    {"event_type": "token", "data": "child result", "sequence": 0},
                    {"event_type": "done", "data": null, "sequence": 1}
                ],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "child result"}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let result = &doc["steps"][1]["observation"]["results"][0];
        // A reference holds only the format's resolution keys.
        let reference = result["subagent_trajectory_ref"][0].as_object().unwrap();
        let mut keys: Vec<&str> = reference.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["session_id", "trajectory_id", "trajectory_path"]);
        assert_eq!(reference["trajectory_id"], "s2/worker-c1");
        assert_eq!(
            reference["trajectory_path"],
            "trajectory.json.subagents/1-worker.json"
        );
        let nested = referenced(&doc, result);
        assert_eq!(nested["schema_version"], SCHEMA_VERSION);
        assert_eq!(nested["agent"]["name"], "ish");
        assert_eq!(nested["steps"][0]["step_id"], 1);
        assert_eq!(nested["steps"][0]["message"], "child task");
        assert_eq!(nested["steps"][1]["message"], "child result");
        assert_eq!(nested["final_metrics"]["extra"]["stop_reason"], "end_turn");
    }

    #[test]
    fn a_subagents_tokens_are_in_its_own_steps_and_the_runs_final_metrics_once() {
        // The run's totals include what its subagents used. The nested trajectory keeps the
        // metrics of its own steps and carries no total of its own, so the tokens of the
        // run are the parent's step metrics plus the nested steps' metrics, once.
        let dir = Scratch::new("sub-usage");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-usage");
        w.begin("go").unwrap();
        w.on_event(&event("token", json!("calling")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 100, "completion_tokens": 10}),
        ));
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {"prompt": "p"}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "child result", "stop_reason": "end_turn",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [
                    {"event_type": "token", "data": "child result", "sequence": 0},
                    {"event_type": "usage", "data": {"prompt_tokens": 200, "completion_tokens": 20}, "sequence": 1},
                    {"event_type": "done", "data": null, "sequence": 2}
                ],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "child result"}),
        ));
        w.finish(json!({"total_prompt_tokens": 300, "total_completion_tokens": 30}))
            .unwrap();
        let doc = read(&path);
        let prompt_of = |steps: &Value| -> u64 {
            steps
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|step| step["metrics"]["prompt_tokens"].as_u64())
                .sum()
        };
        let nested = referenced(&doc, &doc["steps"][1]["observation"]["results"][0]);
        assert_eq!(prompt_of(&doc["steps"]), 100);
        assert_eq!(prompt_of(&nested["steps"]), 200);
        assert!(nested["final_metrics"].get("total_prompt_tokens").is_none());
        assert!(nested["final_metrics"].get("total_cost_usd").is_none());
        assert_eq!(
            doc["final_metrics"]["total_prompt_tokens"],
            prompt_of(&doc["steps"]) + prompt_of(&nested["steps"])
        );
    }

    #[test]
    fn stream_retry_discards_superseded_partial_chunks() {
        let dir = Scratch::new("retry");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-retry");
        w.begin("go").unwrap();
        w.on_event(&event("reasoning", json!("wrong ")));
        w.on_event(&event("token", json!("partial ")));
        w.on_event(&event(
            "stream_retry",
            json!({"attempt": 2, "reason": "eof"}),
        ));
        w.on_event(&event("thought", json!("right")));
        w.on_event(&event("token", json!("final")));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let step = &doc["steps"][1];
        assert_eq!(step["message"], "final");
        assert_eq!(step["reasoning_content"], "right");
    }

    #[test]
    fn subagent_arriving_after_tool_end_attaches_to_its_result() {
        let dir = Scratch::new("sub-late");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-late");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {"prompt": "p"}}),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "child result"}),
        ));
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "child result", "stop_reason": "end_turn",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [{"event_type": "token", "data": "child result", "sequence": 0}],
            }),
        ));
        // The run has not ended: the reference resolves through the subagent's own file.
        let doc = read(&path);
        let nested = filed(&dir.0, &doc["steps"][1]["observation"]["results"][0]);
        assert_eq!(nested["steps"][0]["message"], "child task");
        assert_eq!(nested["steps"][1]["message"], "child result");
    }

    /// A subagent's trajectory is written when the subagent ends, once, to a file of its own; the writes that
    /// follow do not repeat it, and the document embeds it when the run ends.
    #[test]
    fn a_subagent_trajectory_is_written_once_and_embedded_when_the_run_ends() {
        let dir = Scratch::new("sub-once");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-once");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        let large = "x".repeat(200_000);
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "deep/worker", "content": "done", "stop_reason": "end_turn",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [{"event_type": "token", "data": large, "sequence": 0}],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "done"}),
        ));
        let file = dir.0.join("trajectory.json.subagents/1-deep_worker.json");
        let written = std::fs::read(&file).unwrap();
        assert!(written.len() > large.len());
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        // Twenty more replies with a tool call each: twenty more writes of the document.
        let before = w.sink.bytes_written;
        for n in 0..20 {
            let id = format!("t{n}");
            w.on_event(&event("token", json!("next")));
            w.on_event(&event(
                "tool_start",
                json!({"name": "read", "id": id, "arguments": {}}),
            ));
            w.on_event(&event(
                "tool_end",
                json!({"name": "read", "id": id, "result": "r"}),
            ));
        }
        let spent = w.sink.bytes_written - before;
        assert!(
            spent < large.len() as u64,
            "{spent} bytes for 20 small steps"
        );
        // Until the run ends the document refers to the file and does not embed it.
        let doc = read(&path);
        assert!(doc.get("subagent_trajectories").is_none());
        let result = &doc["steps"][1]["observation"]["results"][0];
        assert_eq!(
            result["subagent_trajectory_ref"][0]["trajectory_path"],
            "trajectory.json.subagents/1-deep_worker.json"
        );
        assert_eq!(
            filed(&dir.0, result)["trajectory_id"],
            "s-once/deep/worker-c1"
        );
        w.finish(json!({})).unwrap();
        assert!(w.take_write_error().is_none());
        // The finished document embeds what the file holds, and the file was written once.
        let doc = read(&path);
        let result = &doc["steps"][1]["observation"]["results"][0];
        assert_eq!(referenced(&doc, result), &filed(&dir.0, result));
        assert_eq!(doc["subagent_trajectories"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read(&file).unwrap(), written);
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            modified
        );
    }

    #[test]
    fn a_subagent_reported_without_events_keeps_its_task_and_answer() {
        let dir = Scratch::new("sub-bare");
        let path = dir.0.join("trajectory.json");
        // A file an earlier run left for a trajectory at this path, and a file that is not this writer's.
        let folder = dir.0.join("trajectory.json.subagents");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("2-older.json"), "{}").unwrap();
        std::fs::write(folder.join("notes.txt"), "the user's").unwrap();
        let mut w = TrajectoryWriter::new(&path, "m", "s-bare");
        w.begin("go").unwrap();
        assert!(!folder.join("2-older.json").exists());
        assert!(folder.join("notes.txt").exists());
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "what the child found",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "what the child found"}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let nested = referenced(&doc, &doc["steps"][1]["observation"]["results"][0]);
        assert_eq!(nested["steps"][0]["message"], "child task");
        assert_eq!(nested["steps"][1]["source"], "agent");
        assert_eq!(nested["steps"][1]["message"], "what the child found");
        assert_eq!(nested["steps"].as_array().unwrap().len(), 2);
    }

    fn subagent_named(w: &mut TrajectoryWriter, name: &str) {
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": name, "content": "found",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "found"}),
        ));
    }

    /// A subagent's name, however long, gives a file that can be written.
    #[test]
    fn a_long_subagent_name_is_cut_in_the_file_name() {
        let dir = Scratch::new("sub-long");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-long");
        w.begin("go").unwrap();
        subagent_named(&mut w, &"n".repeat(300));
        assert_eq!(w.take_write_error(), None);
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let result = &doc["steps"][1]["observation"]["results"][0];
        let file = result["subagent_trajectory_ref"][0]["trajectory_path"]
            .as_str()
            .unwrap();
        assert_eq!(
            file,
            format!("trajectory.json.subagents/1-{}.json", "n".repeat(64))
        );
        assert_eq!(filed(&dir.0, result)["steps"][0]["message"], "child task");
    }

    /// A link where the subagent folder would be is not followed to delete files.
    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_subagent_folder_is_not_cleared() {
        let dir = Scratch::new("sub-link");
        let elsewhere = dir.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("1-theirs.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.0.join("trajectory.json.subagents")).unwrap();
        let mut w = TrajectoryWriter::new(dir.0.join("trajectory.json"), "m", "s-link");
        w.begin("go").unwrap();
        assert!(elsewhere.join("1-theirs.json").exists());
        // Nor is anything written through it: the subagent's trajectory stays in the document.
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        subagent_named(&mut w, "worker");
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "found"}),
        ));
        w.finish(json!({})).unwrap();
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        let doc = read(&dir.0.join("trajectory.json"));
        assert_eq!(doc["subagent_trajectories"].as_array().unwrap().len(), 1);
    }

    /// What a subagent did is not held until the run ends: the document embeds it from its
    /// file, and a child's stored output stays the view the model saw.
    #[test]
    fn a_subagent_trajectory_is_embedded_from_its_file() {
        let dir = Scratch::new("sub-embed");
        let whole = dir.0.join("whole.out");
        std::fs::write(&whole, "the whole output of the child's command").unwrap();
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-embed");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        let child = |kind: &str, data: Value| serde_json::to_value(event(kind, data)).unwrap();
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "found",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [
                    child("tool_start", json!({"name": "bash", "id": "k", "arguments": {}})),
                    child("tool_end", json!({"name": "bash", "id": "k", "result": "capped view",
                        "raw_output_path": whole.to_string_lossy()})),
                ],
            }),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "found"}),
        ));
        let file = dir.0.join("trajectory.json.subagents/1-worker.json");
        let mut filed = read(&file);
        assert_eq!(
            filed["steps"][1]["observation"]["results"][0]["content"],
            "capped view"
        );
        filed["notes"] = json!("changed on disk");
        std::fs::write(&file, encode(&filed)).unwrap();
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        assert_eq!(doc["subagent_trajectories"], json!([filed]));
    }

    /// A reference names the embedded trajectory by the id that trajectory has, and the steps
    /// replayed from a finished subagent carry no time of their own.
    #[test]
    fn a_reference_uses_the_embedded_id_and_a_replayed_step_has_no_time() {
        let dir = Scratch::new("sub-id");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-id");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({"parent_call_id": "c1", "name": "done", "trajectory": {
                "schema_version": SCHEMA_VERSION, "trajectory_id": "its-own-id", "session_id": "s-id",
                "agent": {"name": "a", "version": "1", "model_name": "m"},
                "steps": [{"step_id": 1, "source": "user", "message": "t"}],
            }}),
        ));
        subagent_named(&mut w, "replayed");
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "found"}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let refs = doc["steps"][1]["observation"]["results"][0]["subagent_trajectory_ref"]
            .as_array()
            .unwrap();
        let ids: Vec<&Value> = doc["subagent_trajectories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["trajectory_id"])
            .collect();
        assert_eq!(refs[0]["trajectory_id"], "its-own-id");
        assert_eq!(refs.len(), 2, "{refs:?}");
        for reference in refs {
            assert!(
                ids.contains(&&reference["trajectory_id"]),
                "{reference} {ids:?}"
            );
        }
        for step in doc["subagent_trajectories"][1]["steps"].as_array().unwrap() {
            assert!(step.get("timestamp").is_none(), "{step}");
        }
    }

    /// A reader that opened the file keeps reading what it opened while two more writes happen.
    #[test]
    fn a_file_a_reader_holds_is_not_rewritten_by_the_next_two_writes() {
        let dir = Scratch::new("held");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-held");
        w.begin("go").unwrap();
        let step = |w: &mut TrajectoryWriter, n: usize| {
            let id = format!("c{n}");
            w.on_event(&event(
                "tool_start",
                json!({"name": "bash", "id": id, "arguments": {}}),
            ));
            w.on_event(&event(
                "tool_end",
                json!({"name": "bash", "id": id, "result": "out ".repeat(n * 10)}),
            ));
        };
        for n in 1..8 {
            let mut held = std::fs::File::open(&path).unwrap();
            let opened = std::fs::read(&path).unwrap();
            step(&mut w, n);
            step(&mut w, n + 100);
            let mut read = Vec::new();
            held.read_to_end(&mut read).unwrap();
            assert!(read == opened, "after write {n}");
        }
        w.finish(json!({})).unwrap();
        assert_eq!(
            read(&path)["steps"][1]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            14
        );
        let beside: Vec<_> = std::fs::read_dir(&dir.0).unwrap().collect();
        assert_eq!(beside.len(), 1, "{beside:?}");
    }

    #[test]
    fn a_retried_model_call_discards_nothing_of_the_reply_before_it() {
        let dir = Scratch::new("retry-next");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-retry-next");
        w.begin("go").unwrap();
        // A reply with a tool call, then the next model call fails once (a 429) before any chunk.
        w.on_event(&event("reasoning", json!("why")));
        w.on_event(&event("token", json!("first")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 7, "completion_tokens": 3}),
        ));
        w.on_event(&event(
            "tool_start",
            json!({"name": "read", "id": "c1", "arguments": {}}),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "read", "id": "c1", "result": "r"}),
        ));
        let retry = event("stream_retry", json!({"attempt": 2, "status": 429}));
        w.on_event(&retry);
        // The second reply makes no call; the call after it fails once too.
        w.on_event(&event("token", json!("second")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 9, "completion_tokens": 1}),
        ));
        w.on_event(&retry);
        w.on_event(&event("token", json!("third")));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4, "{doc}");
        assert_eq!(steps[1]["message"], "first");
        assert_eq!(steps[1]["reasoning_content"], "why");
        assert_eq!(steps[1]["metrics"]["prompt_tokens"], 7);
        assert_eq!(steps[1]["tool_calls"][0]["tool_call_id"], "c1");
        assert_eq!(steps[2]["message"], "second");
        assert_eq!(steps[2]["metrics"]["prompt_tokens"], 9);
        assert_eq!(steps[3]["message"], "third");
    }

    #[test]
    fn text_after_a_reply_whose_call_did_not_run_is_the_next_step() {
        let dir = Scratch::new("rejected");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-rejected");
        w.begin("go").unwrap();
        // The reply's call is rejected, so no tool event follows its usage.
        w.on_event(&event("token", json!("calling a tool")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 5, "completion_tokens": 2}),
        ));
        w.on_event(&event("reasoning", json!("it was refused")));
        w.on_event(&event("token", json!("trying another way")));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 8, "completion_tokens": 4}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3, "{doc}");
        assert_eq!(steps[1]["message"], "calling a tool");
        assert_eq!(steps[1]["metrics"]["prompt_tokens"], 5);
        assert!(steps[1].get("reasoning_content").is_none());
        assert_eq!(steps[2]["message"], "trying another way");
        assert_eq!(steps[2]["reasoning_content"], "it was refused");
        assert_eq!(steps[2]["metrics"]["prompt_tokens"], 8);
    }

    #[test]
    fn a_result_whose_call_was_not_announced_is_kept_with_a_call() {
        let dir = Scratch::new("unannounced");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-unannounced");
        w.begin("go").unwrap();
        w.on_event(&event("token", json!("calling")));
        w.on_event(&event(
            "tool_end",
            json!({"name": "read", "id": "c9", "result": "what the model saw"}),
        ));
        w.finish(json!({})).unwrap();
        let step = &read(&path)["steps"][1];
        assert_eq!(step["tool_calls"][0]["tool_call_id"], "c9");
        assert_eq!(step["tool_calls"][0]["function_name"], "read");
        assert_eq!(
            step["observation"]["results"][0]["content"],
            "what the model saw"
        );
    }

    #[test]
    fn a_subagent_of_an_already_written_step_is_kept_with_its_call() {
        let dir = Scratch::new("sub-orphan");
        let path = dir.0.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-o");
        w.begin("go").unwrap();
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {}}),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"name": "task", "id": "c1", "result": "r"}),
        ));
        w.on_event(&event("token", json!("next reply")));
        w.on_event(&event(
            "subagent",
            json!({"parent_call_id": "c1", "name": "worker", "history": [], "events": []}),
        ));
        w.finish(json!({})).unwrap();
        let doc = read(&path);
        assert!(doc["steps"][1]["observation"]["results"][0]
            .get("subagent_trajectory_ref")
            .is_none());
        let child = &doc["subagent_trajectories"][0];
        assert_eq!(child["trajectory_id"], "s-o/worker-c1");
        assert_eq!(child["extra"]["parent_call_id"], "c1");
    }

    #[test]
    fn a_runs_result_becomes_a_trajectory_of_its_history() {
        let result = json!({
            "trace_id": "t1", "content": "done", "stop_reason": "end_turn", "tool_calls_count": 1,
            "prompt_tokens": 30, "completion_tokens": 7, "total_cost_usd": 0.5,
            "model_usages": [
                {"prompt_tokens": 10, "cached_prompt_tokens": 4, "cache_write_tokens": 2,
                 "completion_tokens": 5, "reasoning_tokens": 3, "total_tokens": 15,
                 "model": "m", "estimated_cost_usd": 0.2},
                {"prompt_tokens": 20, "cached_prompt_tokens": 0, "completion_tokens": 2,
                 "total_tokens": 22, "model": "m", "estimated_cost_usd": 0.3},
            ],
            "history": [
                {"role": "system", "content": [{"type": "text", "text": "rules"}]},
                {"role": "user", "content": [
                    {"type": "text", "text": "look "},
                    {"type": "image", "media_type": "image/png", "data": "AAAA"},
                ]},
                {"role": "assistant",
                 "content": [{"type": "reasoning", "text": "hm"}, {"type": "text", "text": "reading"}],
                 "tool_calls": [{"id": "c1", "name": "read", "arguments": {"path": "a"}}]},
                {"role": "tool", "tool_call_id": "c1", "name": "read",
                 "content": [{"type": "text", "text": "body"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
            ],
        });
        let doc = run_trajectory(&result, None).unwrap();
        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert_eq!(doc["session_id"], "t1");
        assert_eq!(doc["agent"]["model_name"], "m");
        let steps = doc["steps"].as_array().unwrap();
        let sources: Vec<_> = steps.iter().map(|step| &step["source"]).collect();
        assert_eq!(sources, ["system", "user", "agent", "agent"]);
        assert_eq!(steps[1]["message"], "look [image: image/png]");
        assert_eq!(steps[2]["reasoning_content"], "hm");
        assert_eq!(steps[2]["tool_calls"][0]["arguments"]["path"], "a");
        assert_eq!(steps[2]["observation"]["results"][0]["content"], "body");
        assert_eq!(
            steps[2]["metrics"],
            json!({"prompt_tokens": 10, "completion_tokens": 5, "cached_tokens": 4, "cost_usd": 0.2,
                   "extra": {"reasoning_tokens": 3, "cache_write_tokens": 2}})
        );
        assert_eq!(steps[3]["metrics"]["prompt_tokens"], 20);
        assert!(steps.iter().all(|step| step.get("timestamp").is_none()));
        assert_eq!(doc["final_metrics"]["total_steps"], 4);
        assert_eq!(doc["final_metrics"]["total_prompt_tokens"], 30);
        assert_eq!(doc["final_metrics"]["total_cached_tokens"], 4);
        assert_eq!(doc["final_metrics"]["extra"]["stop_reason"], "end_turn");

        // Usages that do not match the replies one to one are given to none of them.
        let mut compacted = result.clone();
        compacted["history"][1]["name"] = json!("ish_compaction");
        compacted["model_usages"].as_array_mut().unwrap().pop();
        let doc = run_trajectory(&compacted, None).unwrap();
        assert_eq!(doc["steps"][1]["source"], "system");
        assert!(doc["steps"][2].get("metrics").is_none());
        assert!(run_trajectory(&json!({"content": "x"}), None)
            .unwrap_err()
            .contains("history"));
    }

    #[test]
    fn a_sessions_log_becomes_a_trajectory_of_its_turns() {
        let mut sequence = 0;
        let mut core = |kind: &str, payload: Value, parent: Option<&str>| {
            sequence += 1;
            CoreEvent {
                event_id: String::new(),
                session_id: "s1".into(),
                sequence,
                kind: kind.into(),
                payload,
                time_ms: 1_700_000_000_000 + sequence as i64,
                parent_tool_call_id: parent.map(str::to_string),
                child_sequence: None,
            }
        };
        let events = [
            core(
                "turn_start",
                json!({"prompt": [{"type": "text", "text": "first"}]}),
                None,
            ),
            core("token", json!({"text": "looking", "attempt": 1}), None),
            core(
                "usage",
                json!({"prompt_tokens": 9, "completion_tokens": 1}),
                None,
            ),
            core(
                "tool_start",
                json!({"id": "c", "name": "task", "arguments": {}}),
                None,
            ),
            core("token", json!({"text": "a child speaks"}), Some("c")),
            core("tool_end", json!({"id": "c", "result": "answer"}), None),
            core(
                "subagent",
                json!({"tool_call_id": "c", "name": "helper", "task": "look", "content": "answer",
                       "stop_reason": "end_turn",
                       "compactions": [{"after_tool_calls": 0, "summary": "so far"}]}),
                None,
            ),
            core(
                "turn_end",
                json!({"stop_reason": "end_turn", "result": {
                    "prompt_tokens": 12, "completion_tokens": 2, "total_cost_usd": 0.25}}),
                None,
            ),
            core(
                "config_changed",
                json!({"key": "model", "value": "second-model"}),
                None,
            ),
            core(
                "turn_start",
                json!({"prompt": [{"type": "text", "text": "second"}]}),
                None,
            ),
            core("token", json!({"text": "cut"}), None),
            core(
                "usage",
                json!({"prompt_tokens": 5, "completion_tokens": 1, "cost_usd": 0.5}),
                None,
            ),
            core(
                "turn_end",
                json!({"stop_reason": "error", "result": {"content": "cut"}}),
                None,
            ),
        ];
        let mut session = SessionTrajectory::new("s1", "first-model");
        events.iter().for_each(|event| session.push(event));
        let doc = session.finish().unwrap();
        let steps = doc["steps"].as_array().unwrap();
        let said: Vec<_> = steps
            .iter()
            .map(|step| {
                (
                    step["source"].as_str().unwrap(),
                    step["message"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            said,
            [
                ("user", "first"),
                ("agent", "looking"),
                ("user", "second"),
                ("agent", "cut")
            ]
        );
        assert_eq!(steps[0]["timestamp"], "2023-11-14T22:13:20.001Z");
        assert_eq!(steps[1]["model_name"], "first-model");
        assert_eq!(steps[3]["model_name"], "second-model");
        let reference = &steps[1]["observation"]["results"][0]["subagent_trajectory_ref"][0];
        assert_eq!(
            doc["subagent_trajectories"][0]["trajectory_id"],
            reference["trajectory_id"]
        );
        let child = &doc["subagent_trajectories"][0]["steps"];
        assert_eq!(child[0]["message"], "look");
        assert_eq!(child[1]["message"], "so far");
        assert_eq!(child[2]["message"], "a child speaks");
        // The first turn's result, and what the second turn's events counted before it failed.
        assert_eq!(doc["final_metrics"]["total_prompt_tokens"], 17);
        assert_eq!(doc["final_metrics"]["total_cost_usd"], 0.75);
        assert_eq!(
            doc["final_metrics"]["extra"],
            json!({"stop_reason": "error", "tool_calls": 1})
        );
    }
}

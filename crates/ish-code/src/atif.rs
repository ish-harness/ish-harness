//! ATIF trajectory writer (the Agent Trajectory Interchange Format, readable by any runner that drives a CLI agent).
//!
//! The writer consumes the run's [`StreamEvent`]s and rewrites the trajectory file, atomically (temp file and rename),
//! each time a step completes, so a process killed at any moment leaves a parseable file holding every completed step.
//! Fidelity does not depend on what the model saw: a tool event carrying `full_result` (the uncapped output) is
//! stored from that field, not from the capped inline `result`.
//!
//! Event contract (`StreamEvent.event_type`, `data`):
//! - `token` (string): text of the agent's reply.
//! - `reasoning` (string or `{text}`): the model's reasoning for the step.
//! - `tool_start` `{id, name, arguments}`: a call, with its full arguments.
//! - `tool_end` `{id, result, full_result?, raw_output_path?}`: its result; `full_result` wins over `result`.
//! - `usage` `{prompt_tokens, completion_tokens, cached_tokens?, cost_usd?}`: metrics of the step in progress.
//! - `compaction` `{summary, ...}`: a context compaction, stored as a system step with its summary.
//! - `subagent` `{parent_call_id, trajectory}`: a finished subagent's own ATIF object, nested under the call that
//!   started it.

use chrono::{SecondsFormat, Utc};
use ish_data_plane::types::StreamEvent;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "ATIF-v1.6";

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
    fn complete(&self) -> bool {
        !self.tool_calls.is_empty() && self.results.len() >= self.tool_calls.len()
    }
}

pub struct TrajectoryWriter {
    path: PathBuf,
    session_id: String,
    model: String,
    version: String,
    steps: Vec<Value>,
    open: Option<OpenStep>,
    pending_subagents: HashMap<String, Value>,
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

impl TrajectoryWriter {
    pub fn new(path: impl Into<PathBuf>, model: &str, session_id: &str) -> Self {
        Self {
            path: path.into(),
            session_id: session_id.into(),
            model: model.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            steps: Vec::new(),
            open: None,
            pending_subagents: HashMap::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Records the task as the first (user) step and writes the file.
    pub fn begin(&mut self, task: &str) -> Result<(), String> {
        self.push_step(json!({"source": "user", "message": task}));
        self.flush(None)
    }

    fn push_step(&mut self, mut step: Value) {
        let object = step.as_object_mut().expect("step is an object");
        object.insert("step_id".into(), json!(self.steps.len() + 1));
        object
            .entry("timestamp")
            .or_insert_with(|| Value::String(now()));
        self.steps.push(step);
    }

    fn close_open(&mut self) {
        let Some(open) = self.open.take() else { return };
        if open.message.is_empty() && open.reasoning.is_empty() && open.tool_calls.is_empty() {
            return;
        }
        let mut step = Map::new();
        step.insert("timestamp".into(), Value::String(open.started));
        step.insert("source".into(), json!("agent"));
        step.insert("model_name".into(), json!(self.model));
        step.insert("message".into(), json!(open.message));
        if !open.reasoning.is_empty() {
            step.insert("reasoning_content".into(), json!(open.reasoning));
        }
        if !open.tool_calls.is_empty() {
            step.insert("tool_calls".into(), Value::Array(open.tool_calls));
            step.insert("observation".into(), json!({"results": open.results}));
        }
        if let Some(metrics) = open.metrics {
            step.insert("metrics".into(), metrics);
        }
        if !open.raw_output_paths.is_empty() {
            let single = (open.raw_output_paths.len() == 1)
                .then(|| open.raw_output_paths.values().next().cloned())
                .flatten();
            let mut extra = Map::new();
            if let Some(path) = single {
                extra.insert("raw_output_path".into(), path);
            }
            extra.insert(
                "raw_output_paths".into(),
                Value::Object(open.raw_output_paths),
            );
            step.insert("extra".into(), Value::Object(extra));
        }
        self.push_step(Value::Object(step));
    }

    fn open_mut(&mut self) -> &mut OpenStep {
        self.open.get_or_insert_with(|| OpenStep {
            started: now(),
            ..OpenStep::default()
        })
    }

    /// Feeds one run event. Writes the file when a step completes.
    pub fn on_event(&mut self, event: &StreamEvent) {
        let data = &event.data;
        match event.event_type.as_str() {
            "token" | "thought" | "reasoning" | "thinking" => {
                let text = data
                    .as_str()
                    .or_else(|| data.get("text").and_then(Value::as_str))
                    .unwrap_or("");
                // Text after tool results starts the model's next step.
                if self.open.as_ref().is_some_and(|open| open.complete()) {
                    self.close_open();
                    let _ = self.flush(None);
                }
                let open = self.open_mut();
                if event.event_type == "token" {
                    open.message.push_str(text);
                } else {
                    open.reasoning.push_str(text);
                }
            }
            "tool_start" => {
                if self.open.as_ref().is_some_and(|open| open.complete()) {
                    self.close_open();
                    let _ = self.flush(None);
                }
                let call = json!({
                    "tool_call_id": data.get("id").cloned().unwrap_or(Value::Null),
                    "function_name": data.get("name").cloned().unwrap_or(Value::Null),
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
            }
            "tool_end" => {
                let id = data.get("id").cloned().unwrap_or(Value::Null);
                let content = data
                    .get("full_result")
                    .or_else(|| data.get("result"))
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                let mut result = Map::new();
                result.insert("source_call_id".into(), id.clone());
                result.insert("content".into(), Value::String(content));
                if let Some(sub) = id
                    .as_str()
                    .and_then(|call| self.pending_subagents.remove(call))
                {
                    result.insert("subagent_trajectory_ref".into(), json!([sub]));
                }
                let raw = data
                    .get("raw_output_path")
                    .cloned()
                    .filter(|v| v.is_string());
                let open = self.open_mut();
                if let (Some(raw), Some(call)) = (raw, id.as_str()) {
                    open.raw_output_paths.insert(call.to_string(), raw);
                }
                open.results.push(Value::Object(result));
                if open.complete() {
                    self.close_open();
                    let _ = self.flush(None);
                }
            }
            "usage" => {
                let mut metrics = Map::new();
                for (from, to) in [
                    ("prompt_tokens", "prompt_tokens"),
                    ("completion_tokens", "completion_tokens"),
                    ("cached_tokens", "cached_tokens"),
                    ("cost_usd", "cost_usd"),
                ] {
                    if let Some(value) = data.get(from) {
                        metrics.insert(to.into(), value.clone());
                    }
                }
                self.open_mut().metrics = Some(Value::Object(metrics));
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
                let _ = self.flush(None);
            }
            "stream_retry" => {
                if let Some(open) = self.open.as_mut() {
                    open.message.clear();
                    open.reasoning.clear();
                    open.metrics = None;
                }
            }
            "subagent" => {
                let built = self.subagent_trajectory(data);
                if let (Some(parent), Some(trajectory)) = (
                    data.get("parent_call_id").and_then(Value::as_str),
                    built.as_ref(),
                ) {
                    let session = trajectory.get("session_id").cloned().unwrap_or(Value::Null);
                    let reference = json!({"session_id": session, "trajectory": trajectory});
                    // The result may already be stored in the open step or in a closed step.
                    let mut attached = false;
                    if let Some(open) = self.open.as_mut() {
                        for result in open.results.iter_mut() {
                            if result.get("source_call_id").and_then(Value::as_str) == Some(parent)
                            {
                                result["subagent_trajectory_ref"] = json!([reference.clone()]);
                                attached = true;
                            }
                        }
                    }
                    if !attached {
                        'steps: for step in self.steps.iter_mut().rev() {
                            if let Some(results) = step
                                .pointer_mut("/observation/results")
                                .and_then(Value::as_array_mut)
                            {
                                for result in results.iter_mut() {
                                    if result.get("source_call_id").and_then(Value::as_str)
                                        == Some(parent)
                                    {
                                        result["subagent_trajectory_ref"] =
                                            json!([reference.clone()]);
                                        attached = true;
                                        break 'steps;
                                    }
                                }
                            }
                        }
                        if attached {
                            let _ = self.flush(None);
                        }
                    }
                    if !attached {
                        self.pending_subagents.insert(parent.to_string(), reference);
                    }
                }
            }
            _ => {}
        }
    }

    /// The subagent's own ATIF object: a `trajectory` the event carries, else one replayed from its `history` (the
    /// task is the first user message) and its own `events`.
    fn subagent_trajectory(&self, data: &Value) -> Option<Value> {
        if let Some(done) = data.get("trajectory") {
            return Some(done.clone());
        }
        let parent = data.get("parent_call_id").and_then(Value::as_str)?;
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let events: Vec<StreamEvent> =
            serde_json::from_value(data.get("events")?.clone()).unwrap_or_default();
        let history: Vec<ish_data_plane::types::ChatMessage> = data
            .get("history")
            .and_then(|h| serde_json::from_value(h.clone()).ok())
            .unwrap_or_default();
        let task = history
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.text())
            .unwrap_or_default();
        let mut child = TrajectoryWriter::new(
            PathBuf::new(),
            &self.model,
            &format!("{}-{name}-{parent}", self.session_id),
        );
        child.push_step(json!({"source": "user", "message": task}));
        for event in &events {
            child.on_event(event);
        }
        child.close_open();
        let mut metrics = json!({
            "extra": {
                "stop_reason": data.get("stop_reason").cloned().unwrap_or(Value::Null),
                "subagent_name": name,
            }
        });
        if let Some(content) = data.get("content") {
            metrics["extra"]["content"] = content.clone();
        }
        Some(child.document(Some(metrics)))
    }

    /// Completes the in-progress step and writes the file with the run's final metrics.
    pub fn finish(&mut self, final_metrics: Value) -> Result<(), String> {
        self.close_open();
        self.flush(Some(final_metrics))
    }

    fn document(&self, final_metrics: Option<Value>) -> Value {
        let mut doc = json!({
            "schema_version": SCHEMA_VERSION,
            "session_id": self.session_id,
            "agent": {"name": "ish", "version": self.version, "model_name": self.model},
            "steps": self.steps,
        });
        if let Some(mut metrics) = final_metrics {
            metrics["total_steps"] = json!(self.steps.len());
            doc["final_metrics"] = metrics;
        }
        doc
    }

    fn flush(&self, final_metrics: Option<Value>) -> Result<(), String> {
        write_atomic(&self.path, encode(&self.document(final_metrics)).as_bytes())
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
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    write_new(&temp, bytes).map_err(|e| format!("could not write {}: {e}", temp.display()))?;
    std::fs::rename(&temp, path).map_err(|e| format!("could not replace {}: {e}", path.display()))
}

/// A new file with `bytes`. A file left at `path` (a temp file of an earlier run that died) is
/// removed first: an existing file would keep its own mode and owner.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    std::io::Write::write_all(&mut file, bytes)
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

    #[cfg(unix)]
    #[test]
    fn the_trajectory_file_follows_the_umask_and_is_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        // the mode a new file gets under this process's umask
        let root = std::env::temp_dir().join(format!("ish-atif-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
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
        // a temp file left by a run that died is removed, not reused
        let mut stale = path.as_os_str().to_owned();
        stale.push(format!(".tmp-{}", std::process::id()));
        std::fs::write(&stale, b"old").unwrap();
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&path, b"{}").unwrap();
        assert_eq!(mode(&path), expected);
        assert!(!std::path::Path::new(&stale).exists());
        // missing folders are created with default modes
        let created = root.join("new").join("logs");
        write_atomic(&created.join("trajectory.json"), b"{}").unwrap();
        let probe_dir = root.join("probe_dir");
        std::fs::create_dir(&probe_dir).unwrap();
        assert_eq!(mode(&created), mode(&probe_dir));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn steps_carry_full_arguments_results_reasoning_and_nesting() {
        let dir = std::env::temp_dir().join(format!("ish-atif-{}", std::process::id()));
        let path = dir.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s1");
        w.begin("fix it").unwrap();
        let big = "x".repeat(1_000_000);
        w.on_event(&event("reasoning", json!("think")));
        w.on_event(&event(
            "tool_start",
            json!({"id":"c1","name":"bash","arguments":{"command":"ls"}}),
        ));
        w.on_event(&event(
            "subagent",
            json!({"parent_call_id":"c1","trajectory":{"session_id":"sub","steps":[]}}),
        ));
        w.on_event(&event(
            "tool_end",
            json!({"id":"c1","result":"capped","full_result":big,"raw_output_path":"/o/c1.bin"}),
        ));
        w.on_event(&event("compaction", json!({"summary":"short"})));
        w.on_event(&event("token", json!("done")));
        w.finish(json!({"total_prompt_tokens": 1})).unwrap();
        let doc = read(&path);
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0]["source"], "user");
        assert_eq!(steps[1]["reasoning_content"], "think");
        assert_eq!(steps[1]["tool_calls"][0]["arguments"]["command"], "ls");
        assert_eq!(
            steps[1]["observation"]["results"][0]["content"]
                .as_str()
                .unwrap(),
            big
        );
        assert_eq!(steps[1]["extra"]["raw_output_path"], "/o/c1.bin");
        assert_eq!(
            steps[1]["observation"]["results"][0]["subagent_trajectory_ref"][0]["trajectory"]
                ["session_id"],
            "sub"
        );
        assert_eq!(steps[2]["source"], "system");
        assert_eq!(steps[2]["message"], "short");
        assert_eq!(steps[3]["message"], "done");
        assert_eq!(doc["final_metrics"]["total_steps"], 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn line_separators_are_escaped_and_decode_back() {
        let dir = std::env::temp_dir().join(format!("ish-atif-ls-{}", std::process::id()));
        let path = dir.join("t.json");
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
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn killed_mid_step_leaves_a_parseable_prefix_of_completed_steps() {
        let dir = std::env::temp_dir().join(format!("ish-atif-kill-{}", std::process::id()));
        let path = dir.join("t.json");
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
        assert_eq!(doc["steps"].as_array().unwrap().len(), 2);
        assert!(!dir.read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn subagent_event_with_history_and_events_nests_under_its_call() {
        let dir = std::env::temp_dir().join(format!("ish-atif-sub-{}", std::process::id()));
        let path = dir.join("trajectory.json");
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
        let nested = &doc["steps"][1]["observation"]["results"][0]["subagent_trajectory_ref"][0]
            ["trajectory"];
        assert_eq!(nested["steps"][0]["message"], "child task");
        assert_eq!(nested["steps"][1]["message"], "child result");
        assert_eq!(nested["final_metrics"]["extra"]["stop_reason"], "end_turn");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_subagents_tokens_are_in_its_own_steps_and_the_runs_final_metrics_once() {
        // The run's totals include what its subagents used. The nested trajectory keeps the
        // metrics of its own steps and carries no total of its own, so the tokens of the
        // run are the parent's step metrics plus the nested steps' metrics, once.
        let dir = std::env::temp_dir().join(format!("ish-atif-sub-usage-{}", std::process::id()));
        let path = dir.join("trajectory.json");
        let mut w = TrajectoryWriter::new(&path, "m", "s-usage");
        w.begin("go").unwrap();
        w.on_event(&event("token", json!("calling")));
        w.on_event(&event(
            "tool_start",
            json!({"name": "task", "id": "c1", "arguments": {"prompt": "p"}}),
        ));
        w.on_event(&event(
            "usage",
            json!({"prompt_tokens": 100, "completion_tokens": 10}),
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
        let nested = &doc["steps"][1]["observation"]["results"][0]["subagent_trajectory_ref"][0]
            ["trajectory"];
        assert_eq!(prompt_of(&doc["steps"]), 100);
        assert_eq!(prompt_of(&nested["steps"]), 200);
        assert!(nested["final_metrics"].get("total_prompt_tokens").is_none());
        assert!(nested["final_metrics"].get("total_cost_usd").is_none());
        assert_eq!(
            doc["final_metrics"]["total_prompt_tokens"],
            prompt_of(&doc["steps"]) + prompt_of(&nested["steps"])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stream_retry_discards_superseded_partial_chunks() {
        let dir = std::env::temp_dir().join(format!("ish-atif-retry-{}", std::process::id()));
        let path = dir.join("trajectory.json");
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
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn subagent_arriving_after_tool_end_attaches_to_closed_step() {
        let dir = std::env::temp_dir().join(format!("ish-atif-sub-late-{}", std::process::id()));
        let path = dir.join("trajectory.json");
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
        // Step is already closed when the subagent event arrives.
        w.on_event(&event(
            "subagent",
            json!({
                "parent_call_id": "c1", "name": "worker", "content": "child result", "stop_reason": "end_turn",
                "history": [ish_data_plane::types::ChatMessage::user("child task")],
                "events": [{"event_type": "token", "data": "child result", "sequence": 0}],
            }),
        ));
        let doc = read(&path);
        let nested = &doc["steps"][1]["observation"]["results"][0]["subagent_trajectory_ref"][0]
            ["trajectory"];
        assert_eq!(nested["steps"][0]["message"], "child task");
        assert_eq!(nested["steps"][1]["message"], "child result");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

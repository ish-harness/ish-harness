//! The agent's built-in tool set: `bash`, `read`, `edit`, `write` for `coding`, the search
//! tools `grep` and `glob`, the toggled `ls`, `delete` and `eval_code`, read-only mode and
//! the argument-name variants the parsers accept from models (the Rules' explicit exception).

use crate::file_tools::EditSpec;
use crate::file_tools::{Interrupt, ToolOutputRecord};
use crate::os_sandbox::{LocalSandbox, Searched};
use crate::safe_expression;
use async_trait::async_trait;
use ish_data_plane::tool_arguments::{
    own_tool_arguments, BYTE_OFFSET_NAMES, CODE_NAMES, COMMAND_NAMES, CONTENT_NAMES, CWD_NAMES,
    EDITS_NAMES, NEW_NAMES, OLD_NAMES, PATH_NAMES, PATTERN_NAMES, TIMEOUT_NAMES,
};
use ish_data_plane::tool_backend::{ToolBackend, ToolCallError, ToolOutput, ToolWarning};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Which built-in tools an agent mounts. `bash`, `read`, `edit` and `write` are the `coding` set;
/// the rest are the toggles (`tool_toggles.ls`, `.eval_code`, `.delete`, `.grep`, `.glob`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolSelection {
    /// Read-only mode: only `read`, `grep` and `glob` are mounted, whatever else is set.
    pub read_only_mode: bool,
    pub ls: bool,
    pub eval_code: bool,
    pub delete: bool,
    pub grep: bool,
    pub glob: bool,
}

impl ToolSelection {
    /// The warnings naming the toggled tools that read-only mode leaves out.
    pub fn refused(&self) -> Vec<String> {
        [
            ("ls", self.ls),
            ("delete", self.delete),
            ("eval_code", self.eval_code),
        ]
        .into_iter()
        .filter(|(_, on)| self.read_only_mode && *on)
        .map(|(name, _)| format!("tool '{name}' is not mounted in read-only mode"))
        .collect()
    }
}

/// Tools to mount and the warnings (`Warning` events) that mounting produced.
#[derive(Default)]
pub struct MountedTools {
    pub tools: Vec<Arc<dyn ToolBackend>>,
    pub warnings: Vec<String>,
}

fn descriptor(
    name: &str,
    operation: &str,
    description: &str,
    parameters: Value,
    read_only: bool,
) -> Value {
    json!({
        "name": name,
        "operation": operation,
        "description": description,
        "parameters": parameters,
        "result_text_field": "output",
        "read_only": read_only,
        "mutates": !read_only,
        "parallel_safe": read_only,
    })
}

fn bash_descriptor() -> Value {
    descriptor(
        "bash",
        "sandbox.bash",
        "Run a bash command in the workspace (stdin is empty, stdout and stderr are merged). Default timeout 300 s; set `timeout` (seconds) for longer. A timeout stops this call's commands and returns the output so far. Output over 12,000 characters shows its first 4,000 and last 8,000 and names a file holding all of it. Start long-lived servers in a call of their own (`server > log 2>&1 &`).",
        json!({"type":"object","properties":{
            "command":{"type":"string","description":"The bash command."},
            "timeout":{"type":"number","description":"Seconds before the call is stopped (default 300)."},
            "cwd":{"type":"string","description":"Folder to run in (default: the workspace)."}
        },"required":["command"]}),
        false,
    )
}

fn read_descriptor() -> Value {
    let mut read = descriptor(
        "read",
        "sandbox.read",
        "Read a text file with line numbers (from 1). Returns up to 2,000 lines or 51,200 bytes; when there is more it ends with `continue with offset=N` (or `offset=N byte_offset=B` inside a very long line): call again with those values.",
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "offset":{"type":"integer","minimum":1,"description":"First line (default 1)."},
            "limit":{"type":"integer","minimum":1,"description":"Most lines (default 2000)."},
            "byte_offset":{"type":"integer","minimum":0,"description":"Start this many bytes into line `offset`."}
        },"required":["path"]}),
        true,
    );
    // A read of an image answers its text and the image as parts (`sandbox.read`'s `parts`).
    read["result_parts_field"] = json!("parts");
    read
}

fn edit_descriptor() -> Value {
    descriptor(
        "edit",
        "sandbox.edit",
        "Replace text in a file. Each edit's `old_string` must match exactly one place (whitespace differences between lines are tolerated when only one place fits). All edits apply or none does; a failure names every edit not found and shows the closest lines.",
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "edits":{"type":"array","items":{"type":"object","properties":{
                "old_string":{"type":"string"},"new_string":{"type":"string"}
            },"required":["old_string","new_string"]}}
        },"required":["path","edits"]}),
        false,
    )
}

fn write_descriptor() -> Value {
    descriptor(
        "write",
        "sandbox.write",
        "Write a file with the given content, creating parent folders and replacing an existing file.",
        json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}),
        false,
    )
}

fn grep_descriptor() -> Value {
    descriptor(
        "grep",
        "sandbox.grep",
        "Search files for a regular expression; returns `path:line: text` lines. A folder search follows no link.",
        json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","description":"File or folder (default: the workspace)."},"case_sensitive":{"type":"boolean","description":"Default true."}},"required":["pattern"]}),
        true,
    )
}

fn glob_descriptor() -> Value {
    descriptor(
        "glob",
        "sandbox.glob",
        "Find files whose path matches a glob pattern (for example `**/*.rs`). `**` follows no link.",
        json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","description":"Folder to search (default: the workspace)."}},"required":["pattern"]}),
        true,
    )
}

fn ls_descriptor() -> Value {
    descriptor(
        "ls",
        "sandbox.ls",
        "List the files and folders in a folder.",
        json!({"type":"object","properties":{"path":{"type":"string","description":"Default: the workspace."}}}),
        true,
    )
}

fn delete_descriptor() -> Value {
    let mut d = descriptor(
        "delete",
        "sandbox.delete",
        "Delete a file or folder (recursively) inside the workspace.",
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        false,
    );
    d["base_payload"] = json!({"recursive": true});
    d
}

fn eval_descriptor() -> Value {
    descriptor(
        "eval_code",
        "sandbox.eval_expression",
        "Evaluate a small arithmetic or string expression without running a process.",
        json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"]}),
        true,
    )
}

pub(crate) fn output_read_descriptor() -> Value {
    descriptor(
        "read",
        "sandbox.read_output",
        "Read a stored full tool output (a path named in an omission marker) with line numbers from 1. Returns up to 2,000 lines or 51,200 bytes; when there is more it ends with `continue with offset=N` (or `offset=N byte_offset=B`).",
        json!({"type":"object","properties":{
            "path":{"type":"string"},
            "offset":{"type":"integer","minimum":1},
            "limit":{"type":"integer","minimum":1},
            "byte_offset":{"type":"integer","minimum":0}
        },"required":["path"]}),
        true,
    )
}

/// The descriptors of the tools `selection` mounts, in mounting order.
pub fn coding_tool_catalog(selection: &ToolSelection) -> Vec<Value> {
    let mut tools = Vec::new();
    if selection.read_only_mode {
        tools.push(read_descriptor());
        tools.push(grep_descriptor());
        tools.push(glob_descriptor());
        return tools;
    }
    tools.push(bash_descriptor());
    tools.push(read_descriptor());
    tools.push(edit_descriptor());
    tools.push(write_descriptor());
    if selection.grep {
        tools.push(grep_descriptor());
    }
    if selection.glob {
        tools.push(glob_descriptor());
    }
    if selection.ls {
        tools.push(ls_descriptor());
    }
    if selection.delete {
        tools.push(delete_descriptor());
    }
    if selection.eval_code {
        tools.push(eval_descriptor());
    }
    tools
}

impl LocalSandbox {
    /// The built-in tools `selection` mounts, bound to this sandbox, with the warnings for toggled
    /// tools that read-only mode leaves out.
    pub fn coding_tools(&self, selection: &ToolSelection) -> MountedTools {
        let shared = Arc::new(self.clone());
        let tools = coding_tool_catalog(selection)
            .into_iter()
            .map(|descriptor| {
                Arc::new(CodingTool {
                    added: None,
                    sandbox: shared.clone(),
                    descriptor,
                }) as Arc<dyn ToolBackend>
            })
            .collect();
        MountedTools {
            tools,
            warnings: selection.refused(),
        }
    }

    /// Adds the output-folder `read` when `tools`, the tools this sandbox mounted, hold neither
    /// `bash` nor `read`, so a stored full output stays reachable (Rules: nothing is discarded).
    /// Pass only this sandbox's own tools: a host or MCP tool of the same name cannot open this
    /// sandbox's output folder.
    pub fn mount_output_reader(&self, tools: &mut Vec<Arc<dyn ToolBackend>>) {
        if tools.iter().any(|t| matches!(t.name(), "bash" | "read")) {
            return;
        }
        tools.push(self.output_reader("read"));
    }

    /// The output-folder `read` tool of this sandbox under `name` (`read`, or another name when a
    /// tool called `read` is already in the run).
    pub fn output_reader(&self, name: &str) -> Arc<dyn ToolBackend> {
        let mut descriptor = output_read_descriptor();
        descriptor["name"] = Value::String(name.to_string());
        Arc::new(CodingTool {
            added: None,
            sandbox: Arc::new(self.clone()),
            descriptor,
        })
    }
}

// ---- argument parsing -------------------------------------------------------------------

fn pick<'a>(arguments: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names
        .iter()
        .find_map(|name| arguments.get(*name).filter(|v| !v.is_null()))
}

/// The argument of a call under one of `names`, as one that judges the call reads it. `Err` (the first
/// of `names`): it is there and is no string, so it cannot be judged, and is never read as absent.
pub fn judged_argument(
    arguments: &Value,
    names: &[&'static str],
) -> Result<Option<String>, &'static str> {
    match pick(arguments, names) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(names[0]),
    }
}

pub(crate) fn pick_string(arguments: &Value, names: &[&str]) -> Option<String> {
    pick(arguments, names).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        _ => None,
    })
}

pub(crate) fn pick_number(arguments: &Value, names: &[&str]) -> Option<f64> {
    pick(arguments, names).and_then(|v| match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

pub(crate) fn pick_count(arguments: &Value, names: &[&str]) -> Result<Option<usize>, String> {
    match pick_number(arguments, names) {
        None => Ok(None),
        Some(n) if n >= 0.0 && n.fract() == 0.0 && n <= u64::MAX as f64 => Ok(Some(n as usize)),
        Some(n) => Err(format!("expected a non-negative integer, got {n}")),
    }
}

/// The file path argument of a call, whatever name the model used.
pub fn argument_path(arguments: &Value) -> Option<String> {
    pick_string(arguments, PATH_NAMES)
}

/// The search pattern of a call, whatever name the model used.
pub fn argument_pattern(arguments: &Value) -> Option<String> {
    pick_string(arguments, PATTERN_NAMES)
}

pub(crate) fn parameter_list(schema: &Value) -> String {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    schema["properties"]
        .as_object()
        .map(|props| {
            props
                .iter()
                .map(|(name, spec)| {
                    let kind = spec["type"].as_str().unwrap_or("any");
                    if required.contains(&name.as_str()) {
                        format!("{name} ({kind}, required)")
                    } else {
                        format!("{name} ({kind})")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// What a `bash`, `write` or `edit` call asks for, read from its arguments exactly as the tool
/// reads them (every argument name the tool accepts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutatingCall {
    /// `cwd`: the folder the call names to run in, if it names one.
    Bash {
        command: String,
        cwd: Option<String>,
    },
    Write {
        path: String,
        content: String,
    },
    Edit {
        path: String,
        edits: Vec<EditSpec>,
    },
}

/// The [`MutatingCall`] of a call to `tool`, or why its arguments are not valid for it. The tools
/// run what this returns, so a preview built from it shows what the call will do.
pub fn mutating_call(tool: &str, arguments: &Value) -> Result<MutatingCall, String> {
    let path = || argument_path(arguments).ok_or("missing 'path'");
    match tool {
        "bash" => Ok(MutatingCall::Bash {
            command: pick_string(arguments, COMMAND_NAMES).ok_or("missing 'command'")?,
            cwd: pick_string(arguments, CWD_NAMES),
        }),
        "write" => Ok(MutatingCall::Write {
            path: path()?,
            content: pick_string(arguments, CONTENT_NAMES).ok_or("missing 'content'")?,
        }),
        "edit" => Ok(MutatingCall::Edit {
            path: path()?,
            edits: edits_from(arguments)?,
        }),
        other => Err(format!("'{other}' is not a bash, write or edit call")),
    }
}

fn edits_from(arguments: &Value) -> Result<Vec<EditSpec>, String> {
    let one = |value: &Value| -> Result<EditSpec, String> {
        let old = pick_string(value, OLD_NAMES).ok_or("each edit needs old_string")?;
        let new = pick_string(value, NEW_NAMES).ok_or("each edit needs new_string")?;
        Ok(EditSpec {
            old_string: old,
            new_string: new,
        })
    };
    match pick(arguments, EDITS_NAMES) {
        Some(Value::Array(items)) => items.iter().map(one).collect(),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(items)) => items.iter().map(one).collect(),
            Ok(single @ Value::Object(_)) => Ok(vec![one(&single)?]),
            _ => Err("edits must be an array of {old_string, new_string}".into()),
        },
        Some(single @ Value::Object(_)) => Ok(vec![one(single)?]),
        Some(_) => Err("edits must be an array of {old_string, new_string}".into()),
        // A flat {path, old_string, new_string} is one edit.
        None => Ok(vec![one(arguments)?]),
    }
}

/// Adds to the parameters of `bash` the two with which a command asks to run outside its session's confinement.
pub fn offer_unconfined(parameters: &mut Value) {
    parameters["properties"]["unconfined"] = json!({"type":"boolean","description":"Ask to run this one command outside the sandbox, when it needs what the sandbox refuses. A person may be asked."});
    parameters["properties"]["reason"] =
        json!({"type":"string","description":"With `unconfined`: why the command needs it."});
}

// ---- the tool backend ------------------------------------------------------------------

struct CodingTool {
    sandbox: Arc<LocalSandbox>,
    descriptor: Value,
    /// The folder a session added that the call works in instead of the sandbox's own.
    added: Option<std::path::PathBuf>,
}

impl CodingTool {
    fn name_str(&self) -> &str {
        self.descriptor["name"].as_str().unwrap_or_default()
    }

    fn bad(&self, problem: &str) -> String {
        format!(
            "{}: {problem}. Parameters: {}.",
            self.name_str(),
            parameter_list(&self.descriptor["parameters"])
        )
    }

    fn required_path(&self, arguments: &Value) -> Result<String, String> {
        argument_path(arguments).ok_or_else(|| self.bad("missing 'path'"))
    }

    /// Runs the tool: the result text and the record of its full-output file, when it has one.
    async fn run(
        &self,
        arguments: Value,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(String, Option<ToolOutputRecord>), String> {
        let arguments = own_tool_arguments(self.name_str(), &self.parameters(), arguments)?;
        if self.name_str() == "bash" {
            let (sandbox, arguments) = self.reaching(arguments, CWD_NAMES);
            let (command, cwd) = match mutating_call("bash", &arguments) {
                Ok(MutatingCall::Bash { command, cwd }) => (command, cwd),
                Ok(_) => unreachable!("a bash call parses as a bash call"),
                Err(error) => return Err(self.bad(&error)),
            };
            let timeout = pick_number(&arguments, TIMEOUT_NAMES);
            // Accepted only where `parameters` offers it.
            let sandbox = if arguments["unconfined"] == true {
                self.outside(&command, &arguments)?;
                sandbox.let_out()
            } else {
                sandbox
            };
            // Dropping this future (the run was cancelled) cancels the call at its job supervisor, as a
            // timeout would; what survives it is listed as a job (`JobController::run_call`).
            return sandbox
                .tool_bash_output(&command, timeout, cwd.as_deref())
                .await
                .map(|(text, record)| (text, Some(record)));
        }
        let (sandbox, arguments, raise) = self.call_sandbox(arguments);
        let added = (sandbox.root_dir != self.sandbox.root_dir).then(|| sandbox.root_dir.clone());
        let tool = CodingTool {
            sandbox,
            descriptor: self.descriptor.clone(),
            added,
        };
        let work = move || {
            if tool.descriptor["operation"].as_str() == Some("sandbox.read") {
                if let Some(path) = argument_path(&arguments) {
                    if let Some((text, _, _)) = tool.sandbox.tool_read_image(&path)? {
                        return Ok((text, None));
                    }
                }
            }
            tool.sync_call(&arguments)
        };
        blocking(&raise, cancellation, work)
            .await
            .map_err(|e| format!("Sandbox tool worker failed: {e}"))?
    }

    /// The tool's parameters as they are now: `bash` has two more where a command may ask to run outside its session's
    /// confinement.
    fn parameters(&self) -> Value {
        let mut parameters = self.descriptor["parameters"].clone();
        if self.name_str() == "bash" && self.sandbox.may_ask() {
            offer_unconfined(&mut parameters);
        }
        parameters
    }

    /// Takes the permission of one command that asks to run outside its session's confinement.
    fn outside(&self, command: &str, arguments: &Value) -> Result<(), String> {
        let reason = arguments["reason"].as_str().unwrap_or_default();
        if reason.trim().is_empty() {
            return Err(self.bad("`unconfined` needs a `reason`"));
        }
        let let_out = crate::jobs::current_job_owner()
            .and_then(|owner| Some((owner.sandbox?, owner.call)))
            .is_some_and(|(sandbox, call)| sandbox.take_let_out(&call, command));
        if !let_out {
            return Err(
                "bash: nobody allowed this command to run outside the sandbox; it was not run."
                    .into(),
            );
        }
        Ok(())
    }

    /// The sandbox a call works in, with what the running session gives it, and the call's arguments for it: a path
    /// (the first of `names` that is there) in a folder the session added is absolute then.
    fn reaching(&self, mut arguments: Value, names: &[&str]) -> (LocalSandbox, Value) {
        let reach = crate::session_reach::current();
        let mut sandbox = (*self.sandbox).clone();
        sandbox
            .secret_env_vars
            .extend(reach.secret_env.iter().cloned());
        sandbox.own_files.clone_from(&reach.own_files);
        let given = names.iter().find(|name| arguments.get(**name).is_some());
        if let Some(Value::String(path)) = given.and_then(|name| arguments.get_mut(*name)) {
            if let Some((folder, absolute)) = reach.folder_of(&self.sandbox, path) {
                sandbox.root_dir = folder;
                *path = absolute;
            }
        }
        (sandbox, arguments)
    }

    /// [`Self::reaching`] with a fresh interrupt flag for one call, and a guard that raises the flag when dropped.
    fn call_sandbox(&self, arguments: Value) -> (Arc<LocalSandbox>, Value, RaiseOnDrop) {
        // The reader of stored output has the output folder only.
        let names: &[&str] = match self.descriptor["operation"].as_str() {
            Some("sandbox.read_output") => &[],
            _ => PATH_NAMES,
        };
        let (mut sandbox, arguments) = self.reaching(arguments, names);
        sandbox.interrupt = Interrupt::default();
        sandbox.output_masker = crate::jobs::current_output_masker();
        let guard = RaiseOnDrop(sandbox.interrupt.clone());
        (Arc::new(sandbox), arguments, guard)
    }

    /// The results of a search in an added folder name it, as those outside the workspace do.
    fn search_root(
        &self,
        path: &str,
    ) -> Result<(LocalSandbox, String, Option<std::path::PathBuf>), String> {
        let (scoped, relative, outside) = self.sandbox.search_root(path)?;
        Ok((scoped, relative, outside.or_else(|| self.added.clone())))
    }

    fn sync_call(&self, arguments: &Value) -> Result<(String, Option<ToolOutputRecord>), String> {
        let plain = |r: Result<String, String>| r.map(|t| (t, None));
        let sandbox = &self.sandbox;
        let count = |names: &[&str]| pick_count(arguments, names).map_err(|e| self.bad(&e));
        match (self.name_str(), self.descriptor["operation"].as_str()) {
            (_, Some("sandbox.read_output")) => {
                let path = self.required_path(arguments)?;
                plain(sandbox.read_output_file(
                    &path,
                    count(&["offset"])?.unwrap_or(1),
                    count(&["limit"])?.unwrap_or(crate::file_tools::READ_MAX_LINES),
                    count(BYTE_OFFSET_NAMES)?.unwrap_or(0),
                ))
            }
            ("read", _) => {
                let path = self.required_path(arguments)?;
                plain(sandbox.tool_read(
                    &path,
                    count(&["offset"])?.unwrap_or(1),
                    count(&["limit"])?.unwrap_or(crate::file_tools::READ_MAX_LINES),
                    count(BYTE_OFFSET_NAMES)?.unwrap_or(0),
                ))
            }
            ("write", _) | ("edit", _) => {
                match mutating_call(self.name_str(), arguments).map_err(|e| self.bad(&e))? {
                    MutatingCall::Write { path, content } => {
                        plain(sandbox.tool_write(&path, &content))
                    }
                    MutatingCall::Edit { path, edits } => plain(sandbox.tool_edit(&path, &edits)),
                    MutatingCall::Bash { .. } => unreachable!("bash is run above"),
                }
            }
            ("delete", _) => {
                let path = self.required_path(arguments)?;
                plain(sandbox.delete(&path, true))
            }
            ("ls", _) => {
                let path = pick_string(arguments, PATH_NAMES).unwrap_or_else(|| ".".into());
                let (scoped, relative, outside) = self.search_root(&path)?;
                let listing = scoped.ls_found(&relative)?;
                sandbox.store_and_cap(
                    "ls",
                    prefixed(listing, outside.as_deref(), false).as_bytes(),
                )
            }
            ("glob", _) => {
                let pattern = pick_string(arguments, PATTERN_NAMES)
                    .ok_or_else(|| self.bad("missing 'pattern'"))?;
                let path = pick_string(arguments, PATH_NAMES).unwrap_or_else(|| ".".into());
                let (scoped, relative, outside) = self.search_root(&path)?;
                let found = scoped.glob_found(&pattern, &relative)?;
                sandbox.store_and_cap("glob", prefixed(found, outside.as_deref(), true).as_bytes())
            }
            ("grep", _) => {
                let pattern = pick_string(arguments, PATTERN_NAMES)
                    .ok_or_else(|| self.bad("missing 'pattern'"))?;
                let path = pick_string(arguments, PATH_NAMES).unwrap_or_else(|| ".".into());
                let case_sensitive = arguments
                    .get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let (scoped, relative, outside) = self.search_root(&path)?;
                let found = scoped.grep_found(&pattern, &relative, case_sensitive)?;
                sandbox.store_and_cap("grep", prefixed(found, outside.as_deref(), true).as_bytes())
            }
            ("eval_code", _) => {
                let code =
                    pick_string(arguments, CODE_NAMES).ok_or_else(|| self.bad("missing 'code'"))?;
                Ok((safe_expression::evaluate(&code), None))
            }
            (name, _) => Err(format!("Unknown sandbox tool '{name}'")),
        }
    }
}

/// Prefix result lines with the folder a search ran in when it lies outside the workspace; what is said about
/// the search stands as it is.
fn prefixed(found: Searched, outside: Option<&std::path::Path>, per_line: bool) -> String {
    let mut all = found.lines;
    if let Some(dir) = outside.filter(|_| !all.is_empty()) {
        let dir = dir.to_string_lossy();
        if per_line {
            for line in &mut all {
                *line = format!("{}/{line}", dir.trim_end_matches('/'));
            }
        } else {
            all.insert(0, format!("{dir}:"));
        }
    }
    all.extend(found.notes);
    all.join("\n")
}

/// The folder a sandbox operation that reads or changes files works in.
pub fn sandbox_workspace(operation: &str, sandbox: &LocalSandbox) -> Option<std::path::PathBuf> {
    match operation {
        "sandbox.read" | "sandbox.write" | "sandbox.edit" | "sandbox.bash" => {
            sandbox.tool_path(".").ok()
        }
        _ => None,
    }
}

/// The file a call of `sandbox.write` or `sandbox.edit` writes; `None` for any other operation.
pub fn sandbox_written_file(
    operation: &str,
    sandbox: &LocalSandbox,
    arguments: &Value,
) -> Option<std::path::PathBuf> {
    if !matches!(operation, "sandbox.write" | "sandbox.edit") {
        return None;
    }
    reached_path(sandbox, arguments.get("path")?.as_str()?).ok()
}

/// What a tool of a sandbox operation answers to [`ToolBackend::delegable_path`]: `read`, `write`,
/// `edit` (the file) and `bash` (its `cwd`) resolve the path with the workspace rule they apply
/// themselves (`tool_path`); the output-folder reader and every other tool have none to hand over.
pub fn sandbox_delegable_path(
    operation: &str,
    sandbox: &LocalSandbox,
    path: &str,
) -> Option<Result<std::path::PathBuf, String>> {
    match operation {
        "sandbox.read" | "sandbox.write" | "sandbox.edit" | "sandbox.bash" => {
            Some(reached_path(sandbox, path))
        }
        _ => None,
    }
}

/// [`ToolBackend::delegated_command_timeout`] of a sandbox operation: `bash` gives a command another
/// host runs its own default timeout (300 s unless the sandbox sets one). A confined command is not
/// handed over: nothing would confine it there.
pub fn sandbox_delegated_timeout(
    operation: &str,
    sandbox: &LocalSandbox,
    requested: Option<f64>,
) -> Option<Result<f64, String>> {
    (operation == "sandbox.bash" && sandbox.confinement_now().is_none())
        .then(|| sandbox.bash_timeout(requested))
}

/// [`ToolBackend::delegated_command_result`] of a sandbox operation: `bash` caps and stores the
/// output another host's command printed as its own.
pub fn sandbox_delegated_result(
    operation: &str,
    sandbox: &LocalSandbox,
    outcome: &ish_data_plane::tool_backend::DelegatedCommandOutcome,
) -> Option<Result<String, String>> {
    (operation == "sandbox.bash").then(|| sandbox.delegated_bash_result(outcome))
}

/// The file `path` names for a tool of `sandbox`, also in a folder the running session added.
fn reached_path(sandbox: &LocalSandbox, path: &str) -> Result<std::path::PathBuf, String> {
    match crate::session_reach::current().folder_of(sandbox, path) {
        Some((folder, absolute)) => {
            let mut sandbox = sandbox.clone();
            sandbox.root_dir = folder;
            sandbox.tool_path(&absolute)
        }
        None => sandbox.tool_path(path),
    }
}

#[async_trait]
impl ToolBackend for CodingTool {
    fn name(&self) -> &str {
        self.name_str()
    }

    fn description(&self) -> &str {
        self.descriptor["description"].as_str().unwrap_or_default()
    }

    fn schema_json(&self) -> Option<Value> {
        Some(self.parameters())
    }

    fn read_only(&self) -> bool {
        self.descriptor["read_only"].as_bool().unwrap_or(false)
    }

    fn mutates(&self) -> bool {
        self.descriptor["mutates"].as_bool().unwrap_or(true)
    }

    fn own_confinement(&self) -> Option<ish_data_plane::events::CallConfinement> {
        self.sandbox.own_confinement()
    }
    fn own_tool(&self) -> bool {
        true
    }

    fn parallel_safe(&self) -> bool {
        self.descriptor["parallel_safe"].as_bool().unwrap_or(false)
    }

    /// `bash` opens the files itself.
    fn output_reader(&self) -> Option<Arc<dyn ToolBackend>> {
        matches!(self.name_str(), "grep" | "glob" | "ls").then(|| {
            let name = self.sandbox.output_reader_name.as_deref();
            self.sandbox.output_reader(name.unwrap_or("read"))
        })
    }

    async fn call_parts(
        &self,
        arguments: Value,
        context: ish_data_plane::tool_backend::ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        self.call_parts_until(arguments, context.cancellation).await
    }

    /// A cancel drops a `bash` call, which its job supervisor then ends. File work is on a thread a dropped call would
    /// leave at work in the folder after the run is over, so the run waits for the call instead.
    fn cancellation_interrupts_in_flight(&self) -> bool {
        self.name_str() == "bash"
    }

    async fn call(&self, arguments: Value) -> Result<String, String> {
        self.run(arguments, None).await.map(|(text, _)| text)
    }

    /// `read`, `write`, `edit` (the file) and `bash` (its `cwd`) resolve the path with the
    /// workspace rule they apply themselves (`tool_path`); the output-folder reader and every
    /// other tool have none to hand over.
    fn delegable_path(&self, path: &str) -> Option<Result<std::path::PathBuf, String>> {
        sandbox_delegable_path(self.descriptor["operation"].as_str()?, &self.sandbox, path)
    }

    fn workspace(&self) -> Option<std::path::PathBuf> {
        sandbox_workspace(self.descriptor["operation"].as_str()?, &self.sandbox)
    }

    fn written_file(&self, arguments: &Value) -> Option<std::path::PathBuf> {
        let schema = &self.descriptor["parameters"];
        let arguments = own_tool_arguments(self.name_str(), schema, arguments.clone()).ok()?;
        let operation = self.descriptor["operation"].as_str()?;
        sandbox_written_file(operation, &self.sandbox, &arguments)
    }

    fn delegated_command_timeout(&self, requested: Option<f64>) -> Option<Result<f64, String>> {
        sandbox_delegated_timeout(
            self.descriptor["operation"].as_str()?,
            &self.sandbox,
            requested,
        )
    }

    fn delegated_command_result(
        &self,
        outcome: &ish_data_plane::tool_backend::DelegatedCommandOutcome,
    ) -> Option<Result<String, String>> {
        sandbox_delegated_result(
            self.descriptor["operation"].as_str()?,
            &self.sandbox,
            outcome,
        )
    }
}

impl CodingTool {
    async fn call_parts_until(
        &self,
        arguments: Value,
        cancellation: Option<&CancellationToken>,
    ) -> Result<ToolOutput, ToolCallError> {
        use ish_data_plane::types::MessagePart;
        let arguments = own_tool_arguments(self.name_str(), &self.parameters(), arguments)
            .map_err(ToolCallError::from_legacy)?;
        if self.descriptor["operation"].as_str() == Some("sandbox.read") {
            if let Some(path) = argument_path(&arguments) {
                let (sandbox, reached, raise) = self.call_sandbox(json!({ "path": path }));
                let path = argument_path(&reached).unwrap_or(path);
                let read = move || sandbox.tool_read_image(&path);
                let image = blocking(&raise, cancellation, read)
                    .await
                    .map_err(|e| ToolCallError::from_legacy(e.to_string()))?
                    .map_err(ToolCallError::from_legacy)?;
                if let Some((text, media_type, data)) = image {
                    return Ok(ToolOutput::from_parts(vec![
                        MessagePart::text(text),
                        MessagePart::image(media_type, data),
                    ]));
                }
            }
        }
        let (text, record) = self
            .run(arguments, cancellation)
            .await
            .map_err(ToolCallError::from_legacy)?;
        let mut output = ToolOutput::text(text);
        if let Some(record) = record {
            output.raw_bytes = record.raw_bytes;
            output.truncated = record.truncated;
            output.omitted_chars = record.omitted_chars as u64;
            output.raw_output_path = Some(record.raw_output_path);
            output.warnings = record
                .warnings
                .into_iter()
                .map(|(code, message)| ToolWarning { code, message })
                .collect();
        }
        Ok(output)
    }
}

/// Runs file work on a blocking thread. The file tools check the call's interrupt flag at safe points: a cancel
/// raises it, as dropping this future does, and the thread is still waited for.
async fn blocking<T: Send + 'static>(
    raise: &RaiseOnDrop,
    cancellation: Option<&CancellationToken>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let mut worker = tokio::task::spawn_blocking(work);
    if let Some(token) = cancellation {
        tokio::select! {
            biased;
            () = token.cancelled() => raise.0.interrupt(),
            done = &mut worker => return done,
        }
    }
    worker.await
}

/// Raises a call's interrupt flag when dropped.
struct RaiseOnDrop(Interrupt);

impl Drop for RaiseOnDrop {
    fn drop(&mut self) {
        self.0.interrupt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that was cancelled is not over while a file call's thread is still at work in the folder.
    #[tokio::test]
    async fn a_cancelled_file_call_waits_for_its_thread() {
        let raise = RaiseOnDrop(Interrupt::default());
        let token = CancellationToken::new();
        let (interrupt, cancel) = (raise.0.clone(), token.clone());
        let work = move || {
            cancel.cancel();
            while !interrupt.is_interrupted() {
                std::thread::yield_now();
            }
            "ended"
        };
        assert_eq!(blocking(&raise, Some(&token), work).await.unwrap(), "ended");
    }

    /// A path, a parameter and a quoted line are the model's and the repository's text.
    #[tokio::test]
    async fn a_refused_file_call_is_read_by_the_model_whatever_it_names() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("a.py"),
            "raise SecurityPolicyError('x')\nkeep\n",
        )
        .unwrap();
        let sandbox = LocalSandbox::new(folder.path().to_str().unwrap());
        let selection = ToolSelection {
            read_only_mode: false,
            ..ToolSelection::default()
        };
        let tools = sandbox.coding_tools(&selection).tools;
        for (tool, arguments) in [
            ("read", json!({"path": "src/ApprovalRequired.tsx"})),
            ("read", json!({"path": "a.py", "ApprovalRequired": true})),
            (
                "edit",
                json!({"path": "a.py", "old_string": "raise SecurityPolicyError('y')", "new_string": "z"}),
            ),
        ] {
            let backend = tools.iter().find(|t| t.name() == tool).unwrap();
            let context = ish_data_plane::tool_backend::ToolCallContext {
                source_data: None,
                cancellation: None,
                trace_id: None,
                parent_span_id: None,
            };
            let outcome = backend.call_parts(arguments, context).await;
            match outcome {
                Err(ToolCallError::Recoverable(text)) => {
                    assert!(
                        text.contains("ApprovalRequired") || text.contains("SecurityPolicyError"),
                        "{text}"
                    );
                }
                other => panic!("{tool}: {other:?}"),
            }
        }
    }

    fn names(tools: &[Value]) -> Vec<&str> {
        tools.iter().map(|t| t["name"].as_str().unwrap()).collect()
    }

    /// A host's permission rules apply to every built-in tool: each name the catalog can mount has
    /// a permission operation, so a renamed or added tool fails here instead of being allowed.
    #[test]
    fn every_built_in_tool_has_a_permission_operation() {
        let all = coding_tool_catalog(&ToolSelection {
            read_only_mode: false,
            ls: true,
            eval_code: true,
            delete: true,
            grep: true,
            glob: true,
        });
        let read_only = coding_tool_catalog(&ToolSelection {
            read_only_mode: true,
            ..ToolSelection::default()
        });
        assert!(all.len() > 4);
        for tool in all.iter().chain(&read_only) {
            let name = tool["name"].as_str().unwrap();
            let operation = ish_data_plane::permissions::file_tool_operation(name);
            assert!(
                operation.is_some(),
                "built-in tool '{name}' has no permission operation"
            );
            // A tool declared read-only is checked as a read.
            if tool["read_only"] == true && name != "eval_code" {
                assert_eq!(operation, Some("read"), "{name}");
            }
        }
    }

    #[test]
    fn the_coding_set_and_the_toggles() {
        let none = coding_tool_catalog(&ToolSelection::default());
        assert_eq!(names(&none), ["bash", "read", "edit", "write"]);
        let all = coding_tool_catalog(&ToolSelection {
            read_only_mode: false,
            ls: true,
            eval_code: true,
            delete: true,
            grep: true,
            glob: true,
        });
        assert_eq!(
            names(&all),
            [
                "bash",
                "read",
                "edit",
                "write",
                "grep",
                "glob",
                "ls",
                "delete",
                "eval_code"
            ]
        );
    }

    #[test]
    fn read_only_mode_overrides_every_toggle() {
        let sel = ToolSelection {
            read_only_mode: true,
            ls: true,
            eval_code: true,
            delete: true,
            grep: false,
            glob: false,
        };
        assert_eq!(names(&coding_tool_catalog(&sel)), ["read", "grep", "glob"]);
        let dir = tempfile::tempdir().unwrap();
        let mounted = LocalSandbox::new(dir.path().to_str().unwrap()).coding_tools(&sel);
        assert_eq!(mounted.tools.len(), 3);
        assert_eq!(mounted.warnings.len(), 3);
        assert!(mounted.tools.iter().all(|t| t.read_only() && !t.mutates()));
    }

    #[test]
    fn argument_variants_resolve_to_one_meaning() {
        let args = json!({"file_path": "a.txt", "old_str": "x", "new_str": "y"});
        assert_eq!(argument_path(&args).as_deref(), Some("a.txt"));
        let edits = edits_from(&args).unwrap();
        assert_eq!(
            edits,
            vec![EditSpec {
                old_string: "x".into(),
                new_string: "y".into()
            }]
        );
        let many = json!({"path": "a", "edits": [{"oldString":"1","newString":"2"},{"old_text":"3","new_text":"4"}]});
        assert_eq!(edits_from(&many).unwrap().len(), 2);
        assert_eq!(
            pick_string(&json!({"cmd": "ls"}), COMMAND_NAMES).as_deref(),
            Some("ls")
        );
        assert_eq!(
            pick_string(&json!({"contents": "c"}), CONTENT_NAMES).as_deref(),
            Some("c")
        );
        assert_eq!(
            pick_string(&json!({"workdir": "d"}), CWD_NAMES).as_deref(),
            Some("d")
        );
        assert_eq!(
            pick_number(&json!({"timeout": "12"}), TIMEOUT_NAMES),
            Some(12.0)
        );
    }
}

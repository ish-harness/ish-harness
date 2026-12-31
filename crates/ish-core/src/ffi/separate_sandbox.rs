//! `sandbox.*` operations on a sandbox that is not a folder of this machine: a container, or a place the application
//! supplies. What works only on this machine is refused here; there is no way from here to a [`LocalSandbox`]
//! (`crate::sandbox::LocalSandbox`).

use super::{coded_error, invalid_argument, UniversalHandleRegistry};
use crate::caps::backend::{
    ContainerOptions, EngineKind, FileError, Mount, SeparateError, SeparateSandbox,
    SeparateSettings, Upload,
};
use crate::caps::jobs::JobOwner;
use crate::caps::Sandbox;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Options of `sandbox.create` and `sandbox.execute` that mean something for commands of this machine alone.
const LOCAL_ONLY: [&str; 10] = [
    "root_dir",
    "process_sandbox",
    "kernel_isolation",
    "network",
    "isolated",
    "max_cpu_seconds",
    "max_memory_bytes",
    "strict_cpu",
    "strict_memory",
    "secret_env_vars",
];

/// Refuses the options of `args` that would be ignored on a separate sandbox. A value that is the default counts as
/// not given: not every language can tell the two apart. `network: false` is not such a value: it asks for a
/// restriction, so it is met only by a sandbox that `has_network` says has none.
fn refuse_local_options(args: &Value, on: &str, has_network: bool) -> Result<(), String> {
    if has_network && args.get("network") == Some(&Value::Bool(false)) {
        return Err(invalid_argument(format!(
            "network: false cannot be honoured {on}: its commands may reach a network"
        )));
    }
    for name in LOCAL_ONLY {
        let given = match args.get(name) {
            None | Some(Value::Null | Value::Bool(false)) => false,
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::String(text)) => name != "root_dir" || text != ".",
            Some(_) => true,
        };
        if given {
            return Err(invalid_argument(format!(
                "{name} is for a sandbox in a folder of this machine and cannot be used {on}"
            )));
        }
    }
    Ok(())
}

/// An error of a separate sandbox with its stable code.
fn told(error: SeparateError) -> String {
    match error.code() {
        Some(code) => coded_error(code, error),
        None => error.to_string(),
    }
}

/// The members of `container`, read by name; one that is not known is refused.
struct Members<'a>(&'a serde_json::Map<String, Value>, &'static str);

impl<'a> Members<'a> {
    fn new(value: &'a Value, what: &'static str, known: &[&str]) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid_argument(format!("{what} must be an object")))?;
        if let Some(name) = object.keys().find(|name| !known.contains(&name.as_str())) {
            return Err(invalid_argument(format!("{what} has no option '{name}'")));
        }
        Ok(Members(object, what))
    }

    fn given<T>(
        &self,
        name: &str,
        kind: &str,
        read: impl Fn(&'a Value) -> Option<T>,
    ) -> Result<Option<T>, String> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => read(value)
                .map(Some)
                .ok_or_else(|| invalid_argument(format!("{}.{name} must be {kind}", self.1))),
        }
    }

    fn text(&self, name: &str) -> Result<Option<String>, String> {
        self.given(name, "a string", |value| value.as_str().map(str::to_string))
    }

    fn switch(&self, name: &str) -> Result<Option<bool>, String> {
        self.given(name, "a boolean", Value::as_bool)
    }

    fn whole(&self, name: &str) -> Result<Option<u64>, String> {
        self.given(name, "a non-negative integer", Value::as_u64)
    }

    fn seconds(&self, name: &str) -> Result<Option<Duration>, String> {
        self.given(name, "a non-negative number of seconds", |value| {
            Duration::try_from_secs_f64(value.as_f64()?).ok()
        })
    }
}

/// `scope` of `options` as whether each session has a sandbox of its own.
pub(super) fn per_session(options: &Value, what: &str) -> Result<bool, String> {
    match options.get("scope") {
        None | Some(Value::Null) => Ok(true),
        Some(Value::String(scope)) if scope == "session" => Ok(true),
        Some(Value::String(scope)) if scope == "shared" => Ok(false),
        Some(other) => Err(invalid_argument(format!(
            "{what}.scope must be 'session' or 'shared', not {other}"
        ))),
    }
}

/// The options `container` of `sandbox.create` gives.
fn container_options(value: &Value, read_only: bool) -> Result<ContainerOptions, String> {
    let members = Members::new(
        value,
        "container",
        &[
            "image",
            "engine",
            "network",
            "memory_bytes",
            "cpus",
            "max_processes",
            "user",
            "environment",
            "mounts",
            "mount_workspace",
            "working_dir",
            "scope",
            "idle_timeout",
            "start_timeout",
        ],
    )?;
    let image = members
        .text("image")?
        .ok_or_else(|| invalid_argument("container.image is required"))?;
    let mut options = ContainerOptions::new(image);
    if let Some(engine) = members.text("engine")? {
        options.engine = Some(EngineKind::from_name(&engine).map_err(invalid_argument)?);
    }
    options.network = members.switch("network")?.unwrap_or(options.network);
    options.memory_bytes = members
        .whole("memory_bytes")?
        .unwrap_or(options.memory_bytes);
    options.cpus = members.given("cpus", "a number", Value::as_f64)?;
    options.max_processes = members
        .whole("max_processes")?
        .unwrap_or(options.max_processes);
    options.user = members.text("user")?;
    let variables = members.given("environment", "an object of strings", |value| {
        value
            .as_object()?
            .iter()
            .map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
            .collect()
    })?;
    options.environment = variables.unwrap_or_default();
    let mounts = members.given("mounts", "a list", Value::as_array)?;
    for mount in mounts.into_iter().flatten() {
        let mount = Members::new(mount, "container.mounts", &["source", "target", "writable"])?;
        let required = |name: &str| {
            mount
                .text(name)?
                .ok_or_else(|| invalid_argument(format!("container.mounts.{name} is required")))
        };
        options.mounts.push(Mount {
            source: PathBuf::from(required("source")?),
            target: required("target")?,
            writable: mount.switch("writable")?.unwrap_or(false) && !read_only,
        });
    }
    options.mount_workspace = members.switch("mount_workspace")?.unwrap_or(false);
    options.workspace_writable = !read_only;
    if let Some(folder) = members.text("working_dir")? {
        options.working_dir = folder;
    }
    options.per_session = per_session(value, "container")?;
    options.idle_timeout = members
        .seconds("idle_timeout")?
        .unwrap_or(options.idle_timeout);
    options.start_timeout = members
        .seconds("start_timeout")?
        .unwrap_or(options.start_timeout);
    Ok(options)
}

/// The separate sandbox `args` of `sandbox.create` ask for; `None` when they ask for a folder of this machine.
pub(super) fn create(
    args: &Value,
    read_only: bool,
    reg: &UniversalHandleRegistry,
) -> Result<Option<SeparateSandbox>, String> {
    let given = |name: &str| args.get(name).filter(|value| !value.is_null());
    let default_timeout = super::overrides::positive_f64(args, "default_timeout")?;
    let made = match (given("container"), given("backend_handle")) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => {
            return Err(invalid_argument(
                "container and backend are two kinds of sandbox: give one of them",
            ))
        }
        (Some(container), None) => {
            let options = container_options(container, read_only)?;
            refuse_local_options(args, "with container", options.network)?;
            SeparateSandbox::in_container(options, &[], default_timeout)
        }
        (None, Some(backend)) => {
            // ish cannot see into the application's sandbox.
            refuse_local_options(args, "with backend", true)?;
            let backend = backend
                .as_str()
                .ok_or_else(|| invalid_argument("backend must be a sandbox backend"))?;
            let places = super::host_sandbox::backend_of(reg, backend)?;
            let settings = SeparateSettings {
                working_dir: places.working_dir.clone(),
                default_timeout,
                folders: Vec::new(),
            };
            SeparateSandbox::new(Arc::new(places), settings)
        }
    };
    made.map(Some).map_err(invalid_argument)
}

/// What `sandbox.create` answers for `sandbox`, its handle aside.
pub(super) fn created(sandbox: &SeparateSandbox, default_timeout: f64) -> Value {
    json!({
        "kernel_isolation_backend": null,
        "root_dir": null,
        "working_dir": sandbox.working_dir(),
        "default_timeout": default_timeout,
        "max_cpu_seconds": null,
        "max_memory_bytes": null,
    })
}

/// The session whose sandbox `args` ask for, else the one this work belongs to.
pub(super) fn owner_of(args: &Value) -> Result<Option<JobOwner>, String> {
    let named = args.get("session_id").and_then(Value::as_str);
    let Some(session) = named else {
        let bound = args.get(super::sandbox_fs::OF_SESSION);
        let bound = bound.and_then(Value::as_str).map(JobOwner::from);
        return Ok(crate::caps::jobs::current_job_owner().or(bound));
    };
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    if super::sessions::works_in(session, handle) {
        return Ok(Some(session.into()));
    }
    Err(coded_error(
        "session_not_found",
        format!("no open session '{session}' works in this sandbox"),
    ))
}

/// The answer about one file.
fn file_answer(path: &str, outcome: Result<Option<Vec<u8>>, FileError>) -> Value {
    let (content, error) = match outcome {
        Ok(content) => (content.map(|bytes| STANDARD.encode(bytes)), None),
        Err(error) => (None, Some(error)),
    };
    let word = error.as_ref().map(FileError::word);
    let message = error.as_ref().map(ToString::to_string);
    json!({"path": path, "content": content, "error": word, "message": message})
}

/// `sandbox.upload_files` and `sandbox.download_files`: whole files, their bytes unchanged.
pub(super) fn files(op: &str, args: &Value, sandbox: Sandbox) -> Result<Value, String> {
    let owner = owner_of(args)?;
    let list = |name: &str| {
        args.get(name)
            .and_then(Value::as_array)
            .ok_or_else(|| invalid_argument(format!("{name} must be a list")))
    };
    let place = |path: Option<&str>| {
        path.map(str::to_string)
            .ok_or_else(|| invalid_argument("a file needs a path"))
    };
    let failed = |error: crate::caps::backend::BackendError| told(SeparateError::Backend(error));
    let answers: Vec<Value> = if op == "sandbox.upload_files" {
        let mut sent = Vec::new();
        for file in list("files")? {
            let content = file.get("content").and_then(Value::as_str);
            let content = content.and_then(|text| STANDARD.decode(text).ok());
            sent.push(Upload {
                path: place(file.get("path").and_then(Value::as_str))?,
                content: content.ok_or_else(|| invalid_argument("a file needs its content"))?,
            });
        }
        let paths: Vec<String> = sent.iter().map(|file| file.path.clone()).collect();
        let work = async move { sandbox.upload_files(sent).await };
        let outcomes = run_for(owner, work)?.map_err(failed)?;
        let outcomes = outcomes.into_iter().map(|outcome| outcome.map(|()| None));
        let answers = paths.iter().zip(outcomes);
        answers.map(|(path, o)| file_answer(path, o)).collect()
    } else {
        let paths = list("paths")?
            .iter()
            .map(|path| place(path.as_str()))
            .collect::<Result<Vec<_>, _>>()?;
        let asked = paths.clone();
        let work = async move { sandbox.download_files(asked).await };
        let outcomes = run_for(owner, work)?.map_err(failed)?;
        let outcomes = outcomes.into_iter().map(|outcome| outcome.map(Some));
        let answers = paths.iter().zip(outcomes);
        answers.map(|(path, o)| file_answer(path, o)).collect()
    };
    Ok(json!({"files": answers}))
}

/// Runs `work` as work of the session `owner`.
fn run_for<T: Send + 'static>(
    owner: Option<JobOwner>,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    super::run_on_shared_ffi_runtime_no_enter(crate::caps::jobs::with_job_owner(owner, work))
}

/// Runs `op`, one of the application's own operations, on `sandbox`. The agent's tools go the way of every sandbox.
pub(super) fn dispatch(
    op: &str,
    args: &Value,
    sandbox: SeparateSandbox,
    default_timeout: f64,
) -> Result<Value, String> {
    let text = |name: &str| {
        args.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let owner = owner_of(args)?;
    let sandbox = match args
        .get(super::sandbox_fs::WORKING_DIR)
        .and_then(Value::as_str)
    {
        Some(folder) => sandbox.with_working_dir(folder)?,
        None => sandbox,
    };
    let (path, op) = (text("path"), op.to_string());
    let work: std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>> = match op.as_str() {
        "sandbox.read_file" => {
            let offset = super::sandbox_fs::optional_nonnegative_usize(args, "offset", 1)?;
            let limit = super::sandbox_fs::optional_nonnegative_usize(args, "limit", 2000)?;
            Box::pin(async move { sandbox.read_file(&path, offset, limit).await })
        }
        "sandbox.write_file" => {
            let content = text("content");
            Box::pin(async move { sandbox.write_file(&path, &content).await })
        }
        "sandbox.edit_file" => {
            let (target, replacement) = (text("target"), text("replacement"));
            Box::pin(async move { sandbox.edit_file(&path, &target, &replacement).await })
        }
        "sandbox.delete" => {
            let recursive = args.get("recursive").and_then(Value::as_bool);
            Box::pin(async move { sandbox.delete(&path, recursive.unwrap_or(false)).await })
        }
        "sandbox.execute" => {
            refuse_local_options(args, "on this sandbox", sandbox.may_reach_network())?;
            let timeout = args
                .get("timeout")
                .and_then(Value::as_f64)
                .unwrap_or(default_timeout);
            if !timeout.is_finite() || timeout <= 0.0 {
                return Err(invalid_argument("timeout must be a positive finite number"));
            }
            let command = text("command");
            Box::pin(async move {
                let (mut output, status) = sandbox.execute(&command, Some(timeout)).await?;
                let Some(status) = status else {
                    return Ok(format!("Error: Command timed out after {timeout} seconds."));
                };
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                Ok(format!("{output}[exit_code: {status}]"))
            })
        }
        other => {
            return Err(coded_error(
                "not_implemented",
                format!("{other} is not available: this sandbox is not a folder of this machine"),
            ))
        }
    };
    let output = run_for(owner, work)?.map_err(told)?;
    Ok(json!({"output": output}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_false_is_met_by_a_sandbox_without_a_network() {
        let asked = json!({"network": false});
        assert!(refuse_local_options(&asked, "on this sandbox", false).is_ok());
        assert!(refuse_local_options(&asked, "on this sandbox", true).is_err());
        assert!(refuse_local_options(&json!({"network": null}), "on this sandbox", true).is_ok());
    }
}

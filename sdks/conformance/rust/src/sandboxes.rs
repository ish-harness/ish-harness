//! Public SDK probes of the sandboxes that are no folder of this machine: an application's own functions, and what a container's options are
//! refused for before any engine is asked. Each reports one `<kind>_results` object observed through the public surface.

use crate::host::InvokeError;
use ish_harness::errors::{
    Error, SandboxGoneError, SandboxUnavailableDetails, SandboxUnavailableError,
};
use ish_harness::types::{
    AgentSessionOptions, ContainerEngine, ContainerOptions, HostModelRequest, ModelResponse,
    SandboxCommand, SandboxCommandResult, SandboxDownload, SandboxExecuteRequest, SandboxFile,
    SandboxFileProblem, SandboxMode, SandboxScope, SandboxSession, SandboxUpload,
    SessionStartRequest, ToolCall,
};
use ish_harness::{
    Agent, ModelChunks, Sandbox, SandboxBackend, SandboxBackendOptions, SandboxOptions,
};
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// An application's sandbox without a machine behind it: files in a map, and commands answered as a shell would answer the text ish sends (its
/// closing marks carry the id of the call).
#[derive(Default)]
struct AppSandbox {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    asked: Mutex<Vec<SandboxCommand>>,
    closed: Mutex<Vec<Option<String>>>,
    second: Mutex<bool>,
    arrived: Condvar,
}

impl AppSandbox {
    fn execute(&self, request: SandboxCommand) -> Result<SandboxCommandResult, Error> {
        let command = request.command.clone();
        self.asked.lock().push(request);
        if command.contains("refuse this") {
            return Err(Error::new(
                "the box is full",
                None,
                Default::default(),
                None,
            ));
        }
        if command.contains("no box today") {
            let details = SandboxUnavailableDetails::default();
            return Err(SandboxUnavailableError::new("there is no box", details).into());
        }
        if command.contains("lost the box") {
            return Err(SandboxGoneError::new("the box is gone").into());
        }
        let mut said = "ran in the app";
        if command.contains("wait for the second") {
            let mut second = self.second.lock();
            if !*second {
                self.arrived.wait_for(&mut second, Duration::from_secs(20));
            }
            said = if *second { "both ran" } else { "alone" };
        } else if command.contains("the second") {
            *self.second.lock() = true;
            self.arrived.notify_all();
        }
        let start = command.find("#ISH-").expect("a mark");
        let mark: String = command[start..]
            .chars()
            .take_while(|c| *c == '#' || *c == '-' || *c == '_' || c.is_ascii_alphanumeric())
            .collect();
        let output = format!("\n{mark} done 0 {}\n{mark} end\n{said}", said.len());
        Ok(SandboxCommandResult::new().output(output).exit_code(0))
    }

    fn upload(&self, request: SandboxUpload) -> Result<Vec<SandboxFile>, Error> {
        let mut failed = Vec::new();
        for file in request.files {
            if file.path.starts_with("/locked/") {
                failed.push(
                    SandboxFile::new()
                        .path(file.path)
                        .error(SandboxFileProblem::PERMISSION_DENIED),
                );
            } else {
                let content = file.content.unwrap_or_default();
                self.files.lock().insert(file.path, content);
            }
        }
        Ok(failed)
    }

    fn download(&self, request: SandboxDownload) -> Result<Vec<SandboxFile>, Error> {
        let files = self.files.lock();
        let read = |path: String| match files.get(&path) {
            Some(content) => SandboxFile::new().path(path).content(content.clone()),
            None => SandboxFile::new()
                .path(path)
                .error(SandboxFileProblem::FILE_NOT_FOUND),
        };
        Ok(request.paths.into_iter().map(read).collect())
    }
}

fn shown(files: Vec<SandboxFile>) -> Value {
    let one =
        |file: SandboxFile| json!({"path": file.path, "bytes": file.content, "error": file.error});
    files.into_iter().map(one).collect()
}

fn failure<T>(result: Result<T, Error>) -> Value {
    match result {
        Ok(_) => json!({"code": null, "message": null}),
        Err(error) => json!({"code": error.code(), "message": error.message()}),
    }
}

/// An application's functions as the sandbox of an agent's tools and of the application's own calls.
pub fn sandbox_backend(_case: &Value) -> Result<Value, InvokeError> {
    let app = Arc::new(AppSandbox::default());
    let (execute, upload, download, close) = (app.clone(), app.clone(), app.clone(), app.clone());
    let backend = SandboxBackend::new(
        SandboxBackendOptions::new()
            .execute(move |request| execute.execute(request))
            .upload_files(move |request| upload.upload(request))
            .download_files(move |request| download.download(request))
            .working_dir("/work")
            .close(move |session: SandboxSession| {
                close.closed.lock().push(session.session_id);
                Ok(())
            }),
    )?;
    let sandbox = Sandbox::new(SandboxOptions::new().backend(&backend))?;
    let mut out = json!({"working_dir": sandbox.working_dir()?, "root_dir": sandbox.root_dir()?});
    let held = sandbox.clone();
    let first = std::thread::spawn(move || held.execute("wait for the second"));
    out["second"] = json!(sandbox.execute("the second")?);
    out["first"] = json!(first.join().expect("the first command")?);
    {
        let asked = app.asked.lock();
        let second = asked
            .iter()
            .find(|c| c.command.contains("the second") && !c.command.contains("wait for"));
        let second = second.expect("the second command");
        out["asked"] =
            json!({"session_id": second.session_id, "timeout_given": second.timeout > 0.0});
    }
    out["uploaded"] = shown(
        sandbox.upload_files([
            SandboxFile::new()
                .path("/work/a.bin")
                .content([0u8, 159, 255]),
            SandboxFile::new().path("/locked/b").content([]),
        ])?,
    );
    out["downloaded"] = shown(sandbox.download_files(["/work/none", "/work/a.bin"])?);
    out["failed"] = failure(sandbox.execute("refuse this"));
    out["unavailable"] = failure(sandbox.execute("no box today"));
    out["gone"] = failure(sandbox.execute("lost the box"));
    let nobody = SandboxExecuteRequest::new().session_id("nobody");
    out["unknown_session"] = failure(sandbox.execute_with("the second", nobody))["code"].clone();

    let before = app.asked.lock().len();
    let agent = |command: &'static str| {
        let called = AtomicBool::new(false);
        Agent::new()
            .model_handler(move |_request: HostModelRequest, _chunks: ModelChunks| {
                if called.swap(true, Ordering::SeqCst) {
                    return Ok(ModelResponse::new().content("done"));
                }
                let mut arguments = serde_json::Map::new();
                arguments.insert("command".into(), json!(command));
                let call = ToolCall::new()
                    .id("call-1")
                    .name("bash")
                    .arguments(arguments);
                Ok(ModelResponse::new().tool_calls([call]))
            })
            .sandbox(&sandbox)
    };
    out["agent"] = json!(agent("build it").run("Build it.")?.content);
    out["agent_without_a_box"] = failure(agent("no box today").run("Build it."))["code"].clone();
    let ran = |c: &SandboxCommand| c.command.contains("build it");
    out["agent_ran_in_app"] = json!(app.asked.lock()[before..].iter().any(ran));
    backend.close()?;
    out["after_backend_close"] = json!(sandbox.execute("still there")?);
    sandbox.close()?;
    out["closed_sessions"] = json!(*app.closed.lock());
    Ok(out)
}

/// The folder of a session is mounted in its container, and its sandbox option has the one value of that.
fn container_session() -> Result<Value, InvokeError> {
    let folder =
        std::env::temp_dir().join(format!("ish-container-session-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).map_err(|error| InvokeError::new(error.to_string()))?;
    let container = ContainerOptions::new()
        .image("img:1")
        .engine(ContainerEngine::PODMAN)
        .mount_workspace(true);
    let sandbox = Sandbox::new(SandboxOptions::new().container(container))?;
    let agent = Agent::new()
        .model_handler(|_: HostModelRequest, _: ModelChunks| {
            Ok(ModelResponse::new().content("done"))
        })
        .sandbox(&sandbox);
    let options = |mode| {
        let options = AgentSessionOptions::new()
            .cwd(folder.to_string_lossy())
            .sandbox(mode);
        SessionStartRequest::new().options(options)
    };
    let refused = failure(agent.start_session_with(options(SandboxMode::OFF)))["code"].clone();
    let session = agent.start_session_with(options(SandboxMode::CONTAINER))?;
    let state = session.info()?.sandbox;
    session.close()?;
    sandbox.close()?;
    let _ = std::fs::remove_dir_all(&folder);
    Ok(json!({
        "refused": refused, "mode": state.mode, "files": state.files, "network": state.network, "backend": state.backend,
        "write_roots": state.write_roots.len(),
    }))
}

/// What a container is refused for before any engine is asked.
pub fn sandbox_container_options(_case: &Value) -> Result<Value, InvokeError> {
    let refusal = |options: SandboxOptions| failure(Sandbox::new(options));
    let image = |image: &str| ContainerOptions::new().image(image);
    let key = image("img:1").environment([("OPENAI_API_KEY", "x")]);
    let shared = image("img:1")
        .scope(SandboxScope::SHARED)
        .mount_workspace(true);
    Ok(json!({
        "shared_workspace": refusal(SandboxOptions::new().container(shared)),
        "session": container_session()?,
        "with_root_dir": refusal(SandboxOptions::new().container(image("img:1")).root_dir("/x")),
        "with_folder_limit": refusal(SandboxOptions::new().container(image("img:1")).max_memory_bytes(1)),
        "key_in_environment": refusal(SandboxOptions::new().container(key)),
        "no_image": refusal(SandboxOptions::new().container(image(""))),
        "relative_working_dir": refusal(SandboxOptions::new().container(image("img:1").working_dir("work"))),
    }))
}

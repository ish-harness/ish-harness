//! Public SDK probes of the sandboxes that are no folder of this machine: an application's own functions, and what a container's options are
//! refused for before any engine is asked. Each reports one `<kind>_results` object observed through the public surface.

use crate::host::InvokeError;
use ish_harness::errors::{
    CancelledDetails, CancelledError, Error, SandboxGoneError, SandboxUnavailableDetails,
    SandboxUnavailableError,
};
use ish_harness::types::{
    AgentRunResponse, AgentSessionOptions, ContainerEngine, ContainerOptions, ContentPart,
    HostModelRequest, ModelResponse, SandboxCommand, SandboxCommandResult, SandboxDownload,
    SandboxDownloadFilesRequest, SandboxExecuteRequest, SandboxFile, SandboxFileProblem,
    SandboxMode, SandboxScope, SandboxSession, SandboxUpload, SessionMode, SessionStartRequest,
    ToolCall,
};
use ish_harness::{
    Agent, AgentSession, ModelChunks, Persistence, PersistenceOptions, Sandbox, SandboxBackend,
    SandboxBackendOptions, SandboxOptions,
};
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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
    /// Whose sandbox each upload and each download meant.
    uploaded_for: Mutex<Vec<Option<String>>>,
    downloaded_for: Mutex<Vec<Option<String>>>,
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
        if command.contains("stop the work") {
            let details = CancelledDetails::default();
            return Err(CancelledError::new("the work was stopped", details).into());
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
        if let Some(word) = self.written(&command) {
            let output = format!("\n{mark} {word}\n{mark} end\n");
            return Ok(SandboxCommandResult::new().output(output).exit_code(0));
        }
        let output = format!("\n{mark} done 0 {}\n{mark} end\n{said}", said.len());
        Ok(SandboxCommandResult::new().output(output).exit_code(0))
    }

    /// The answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its name.
    fn written(&self, command: &str) -> Option<&'static str> {
        let quoted = |name: &str| {
            let (_, rest) = command.split_once(&format!("{name}='"))?;
            Some(rest.split_once('\'')?.0.to_string())
        };
        if command.contains("say ok") {
            let mut files = self.files.lock();
            let content = files.remove(&quoted("; t")?)?;
            files.insert(quoted("p")?, content);
            return Some("ok");
        }
        command.contains("say missing").then_some("missing")
    }

    fn upload(&self, request: SandboxUpload) -> Result<Vec<SandboxFile>, Error> {
        self.uploaded_for.lock().push(request.session_id);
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
        self.downloaded_for.lock().push(request.session_id);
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

/// The options of a backend that is this application's functions.
fn functions_of(app: &Arc<AppSandbox>) -> SandboxBackendOptions {
    let (execute, upload, download, close) = (app.clone(), app.clone(), app.clone(), app.clone());
    SandboxBackendOptions::new()
        .execute(move |request| execute.execute(request))
        .upload_files(move |request| upload.upload(request))
        .download_files(move |request| download.download(request))
        .working_dir("/work")
        .close(move |session: SandboxSession| {
            close.closed.lock().push(session.session_id);
            Ok(())
        })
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
    let backend = SandboxBackend::new(functions_of(&app))?;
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
    out["cancelled"] = failure(sandbox.execute("stop the work"));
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
    out["agent_cancelled"] = failure(agent("stop the work").run("Build it."))["code"].clone();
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
    Sandbox::new(
        SandboxOptions::new()
            .container(image("img:1"))
            .network(false),
    )?
    .close()?;
    let open = Sandbox::new(SandboxOptions::new().container(image("img:1").network(true)))?;
    let command = failure(open.execute_with("true", SandboxExecuteRequest::new().network(false)));
    open.close()?;
    Ok(json!({
        "network_off_with_a_network": refusal(SandboxOptions::new().container(image("img:1").network(true)).network(false)),
        "network_off_without_one": "accepted",
        "command_network_off": command,
        "shared_workspace": refusal(SandboxOptions::new().container(shared)),
        "session": container_session()?,
        "with_root_dir": refusal(SandboxOptions::new().container(image("img:1")).root_dir("/x")),
        "with_folder_limit": refusal(SandboxOptions::new().container(image("img:1")).max_memory_bytes(1)),
        "key_in_environment": refusal(SandboxOptions::new().container(key)),
        "no_image": refusal(SandboxOptions::new().container(image(""))),
        "relative_working_dir": refusal(SandboxOptions::new().container(image("img:1").working_dir("work"))),
    }))
}

/// An agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write` and a path: the
/// file) its model calls a tool with; the model then answers with what it was told of the call.
struct SandboxSessions {
    app: Arc<AppSandbox>,
    backend: SandboxBackend,
    sandbox: Sandbox,
    store: Persistence,
    agent: Agent,
    /// A command that ran on this machine would leave this file.
    mark: PathBuf,
    names: Mutex<HashMap<String, &'static str>>,
}

/// What the model says to the last message: the call its text asks for, or what it was told of one.
fn answer(request: &HostModelRequest, mark: &str) -> ModelResponse {
    let last = request.messages.last().expect("a message");
    let parts = last.content.iter().flatten();
    let words = parts.filter_map(|part| match part {
        ContentPart::TextPart(part) => Some(part.text.as_str()),
        _ => None,
    });
    let text: String = words.collect();
    if last.role == "tool" {
        return ModelResponse::new().content(text);
    }
    let (name, arguments) = match text.strip_prefix("write ") {
        Some(path) => ("write", json!({"path": path, "content": "kept"})),
        None => (
            "bash",
            json!({"command": format!("{text}; echo x > '{mark}'")}),
        ),
    };
    let arguments = arguments.as_object().cloned().unwrap_or_default();
    let call = ToolCall::new().id("call-1").name(name).arguments(arguments);
    ModelResponse::new().tool_calls([call])
}

impl SandboxSessions {
    fn new(
        folder: &Path,
        change: fn(SandboxBackendOptions) -> SandboxBackendOptions,
    ) -> Result<Self, Error> {
        let app = Arc::new(AppSandbox::default());
        let backend = SandboxBackend::new(change(functions_of(&app)))?;
        let sandbox = Sandbox::new(SandboxOptions::new().backend(&backend))?;
        let path = folder.join("sessions.db").to_string_lossy().into_owned();
        let store = Persistence::new(PersistenceOptions::new().path(path))?;
        let mark = folder.join("ran-here");
        let named = mark.to_string_lossy().replace('\\', "/");
        let agent = Agent::new()
            .model_handler(move |request: HostModelRequest, _chunks: ModelChunks| {
                Ok(answer(&request, &named))
            })
            .sandbox(&sandbox)
            .persistence(&store);
        Ok(Self {
            app,
            backend,
            sandbox,
            store,
            agent,
            mark,
            names: Default::default(),
        })
    }

    fn start(&self, name: &'static str) -> Result<(AgentSession, String), Error> {
        let options = AgentSessionOptions::new().mode(SessionMode::AUTO);
        let start = SessionStartRequest::new().options(options);
        let session = self.agent.start_session_with(start)?;
        let id = session.id()?;
        self.names.lock().insert(id.clone(), name);
        Ok((session, id))
    }

    /// The ids the functions were given, under the names of the sessions here.
    fn who(&self, ids: &[Option<String>]) -> Value {
        let names = self.names.lock();
        let name = |id: &String| names.get(id).copied().unwrap_or("unknown");
        ids.iter().map(|id| json!(id.as_ref().map(name))).collect()
    }

    /// For whom the commands with this text ran, each once.
    fn ran_for(&self, text: &str) -> Value {
        let asked = self.app.asked.lock();
        let with = asked.iter().filter(|c| c.command.contains(text));
        self.who(&each_once(with.map(|c| c.session_id.clone())))
    }

    fn ran_for_each(&self, texts: &[&str]) -> Value {
        let each = texts
            .iter()
            .map(|text| (text.to_string(), self.ran_for(text)));
        Value::Object(each.collect())
    }

    fn closed(&self) -> Value {
        self.who(&self.app.closed.lock())
    }

    fn uploaded_for(&self) -> Value {
        self.who(&each_once(self.app.uploaded_for.lock().iter().cloned()))
    }

    fn close(&self) -> Result<(), Error> {
        self.sandbox.close()?;
        self.backend.close()?;
        self.store.close()
    }
}

fn each_once(ids: impl Iterator<Item = Option<String>>) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The model's answer says what it was told of the call it made for this prompt.
fn ask(session: &AgentSession, text: &str) -> Result<AgentRunResponse, Error> {
    let stream = session.prompt(text)?;
    while stream.next()?.is_some() {}
    stream.result()
}

/// `scope: "session"`, the default: each session is told apart by its id, and is closed with it.
fn sessions_of_their_own(folder: &Path) -> Result<Value, InvokeError> {
    let here = SandboxSessions::new(folder, |options| options)?;
    let (one, one_id) = here.start("one")?;
    let (two, two_id) = here.start("two")?;
    let mut out = json!({"ids_differ": one_id != two_id});
    let state = one.info()?.sandbox;
    out["state"] = json!({"mode": state.mode, "backend": state.backend, "files": state.files, "network": state.network});
    let first = ask(&one, "first step")?.content;
    let next = ask(&one, "next step")?.content;
    out["told"] = json!([first, next, ask(&two, "other step")?.content]);
    out["ran_for"] = here.ran_for_each(&["first step", "next step", "other step"]);
    ask(&two, "write /work/two.txt")?;
    out["uploaded_for"] = here.uploaded_for();
    let written = here.app.files.lock().get("/work/two.txt").cloned();
    out["written"] = json!(String::from_utf8_lossy(&written.unwrap_or_default()));
    here.app.downloaded_for.lock().clear();
    let of_one = SandboxDownloadFilesRequest::new().session_id(one_id.as_str());
    here.sandbox
        .download_files_with(["/work/two.txt"], of_one)?;
    let of_two = SandboxExecuteRequest::new().session_id(two_id.as_str());
    here.sandbox.execute_with("asked directly", of_two)?;
    here.sandbox.execute("outside a session")?;
    out["direct"] = json!({"download": here.who(&here.app.downloaded_for.lock()), "execute": here.ran_for("asked directly"), "outside": here.ran_for("outside a session")});
    out["refused"] = json!(ask(&one, "refuse this")?.content);
    out["gone"] = json!(ask(&one, "lost the box")?.content);
    out["unavailable"] = failure(ask(&one, "no box today"));
    out["after_the_errors"] = json!(ask(&one, "step after")?.content);
    out["closed_before"] = here.closed();
    one.close()?;
    out["closed_with_one"] = here.closed();
    let of_one = SandboxExecuteRequest::new().session_id(one_id.as_str());
    out["closed_session"] = failure(here.sandbox.execute_with("too late", of_one))["code"].clone();
    let again = here.agent.load_session(one_id)?;
    out["loaded"] = json!(ask(&again, "loaded step")?.content);
    out["loaded_for"] = here.ran_for("loaded step");
    again.close()?;
    two.close()?;
    out["closed_with_both"] = here.closed();
    here.close()?;
    out["closed_at_the_end"] = here.closed();
    out["ran_on_this_machine"] = json!(here.mark.exists());
    Ok(out)
}

/// `scope: "shared"`: no session is told of, and none closes it.
fn sandbox_shared_by_sessions(folder: &Path) -> Result<Value, InvokeError> {
    let here = SandboxSessions::new(folder, |options| options.scope(SandboxScope::SHARED))?;
    let (one, _) = here.start("one")?;
    let (two, _) = here.start("two")?;
    ask(&one, "first step")?;
    ask(&two, "other step")?;
    ask(&two, "write /work/two.txt")?;
    let mut out = json!({"ran_for": here.ran_for_each(&["first step", "other step"]), "uploaded_for": here.uploaded_for()});
    one.close()?;
    two.close()?;
    out["closed_with_the_sessions"] = here.closed();
    here.close()?;
    out["closed_at_the_end"] = here.closed();
    out["ran_on_this_machine"] = json!(here.mark.exists());
    Ok(out)
}

/// An application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and what a failure becomes.
pub fn sandbox_backend_sessions(case: &Value) -> Result<Value, InvokeError> {
    let folder = |scope: &str| {
        let folder = Path::new(case["storage_path"].as_str().unwrap_or_default()).join(scope);
        std::fs::create_dir_all(&folder).expect("a folder of its own");
        folder
    };
    Ok(
        json!({"session": sessions_of_their_own(&folder("session"))?, "shared": sandbox_shared_by_sessions(&folder("shared"))?}),
    )
}

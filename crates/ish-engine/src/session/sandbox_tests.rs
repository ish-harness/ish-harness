//! A session's sandbox: what it says of it, what its commands meet, and that both change together.
//!
//! What needs a confined command prints `not run here` on a machine that cannot confine one; with
//! `ISH_REQUIRE_CONFINEMENT=1` it fails there.

use super::sandbox::CommandPlaces;
use super::tests::{call, host_with, response, text, ScriptModel, TestFactory};
use super::*;
use ish_caps::coding_tools::ToolSelection;
use ish_data_plane::events::{FilesConfinement, NetworkConfinement, SandboxState};
use std::path::{Path, PathBuf};

fn confined_here(test: &str) -> bool {
    let status = ish_caps::confine::status();
    if !status.files {
        assert!(
            std::env::var_os("ISH_REQUIRE_CONFINEMENT").is_none_or(|v| v != "1"),
            "nothing confines commands here"
        );
        eprintln!("not run here: {test}: nothing confines commands on this machine");
    }
    status.files
}

/// Runs ish's own `bash` in `root`, offers the `sandbox` option, and keeps what the model was offered.
struct Coding {
    inner: Arc<TestFactory>,
    places: CommandPlaces,
    offered: Arc<Mutex<Vec<Value>>>,
}

struct Offered(Arc<ScriptModel>, Arc<Mutex<Vec<Value>>>);

#[async_trait]
impl crate::models::ModelBackend for Offered {
    async fn generate(
        &self,
        history: &[crate::types::ChatMessage],
    ) -> Result<crate::types::ModelResponse, String> {
        self.0.generate(history).await
    }
    async fn generate_with_tools(
        &self,
        history: &[crate::types::ChatMessage],
        tools: &[Value],
    ) -> Result<crate::types::ModelResponse, String> {
        *self.1.lock() = tools.to_vec();
        self.0.generate_with_tools(history, tools).await
    }
}

impl SessionFactory for Coding {
    fn config_options(&self, context: &SessionContext) -> Vec<ConfigOption> {
        vec![ConfigOption {
            key: "sandbox".into(),
            name: "Sandbox".into(),
            description: String::new(),
            value_type: "enum".into(),
            value: json!(context.sandbox.unwrap_or(self.places.sandbox)),
            allowed_values: SandboxMode::ALL.iter().map(|mode| json!(mode)).collect(),
            category: None,
        }]
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let mut agent = self.inner.build_turn(build)?;
        agent.model = Arc::new(Offered(self.inner.model.clone(), self.offered.clone()));
        Ok(agent)
    }
    fn command_places(&self, _context: &SessionContext) -> CommandPlaces {
        self.places.clone()
    }
}

struct World {
    dir: tempfile::TempDir,
    offered: Arc<Mutex<Vec<Value>>>,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["ws", "beside"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        World {
            dir,
            offered: Arc::default(),
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    /// A host over the world's store whose model calls `bash` with each of `calls` in a turn of its own.
    fn host(&self, calls: Vec<Value>, sandbox: SandboxMode) -> SessionHost {
        let bash = ish_caps::LocalSandbox::new(&self.at("ws").to_string_lossy())
            .coding_tools(&ToolSelection {
                read_only_mode: false,
                ls: false,
                eval_code: false,
                delete: false,
                grep: false,
                glob: false,
            })
            .tools;
        let script = calls.into_iter().enumerate().flat_map(|(nr, arguments)| {
            [
                response(None, vec![call(&format!("c{nr}"), "bash", arguments)]),
                response(Some("done"), vec![]),
            ]
        });
        SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&self.dir.path().join("s.db")).unwrap()),
            factory: Arc::new(Coding {
                inner: TestFactory::new(ScriptModel::new(script.collect()), bash),
                places: CommandPlaces {
                    folders: vec![self.at("ws")],
                    sandbox,
                    ..CommandPlaces::default()
                },
                offered: self.offered.clone(),
            }),
            jobs: Arc::new(NoJobs),
        })
    }

    fn touch(&self, name: &str) -> Value {
        json!({"command": format!("echo x > '{}'", self.at(name).display())})
    }
}

/// The `confinement` its one call started with and what it answered.
async fn turn(session: &Arc<Session>) -> (Value, String) {
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        events.push(event);
    }
    let of = |kind: &str| {
        events
            .iter()
            .find(|e| e.kind == kind)
            .unwrap()
            .payload
            .clone()
    };
    let result = of("tool_end")["result"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    (of("tool_start")["confinement"].clone(), result)
}

fn announced(host: &SessionHost, id: &str) -> Vec<SandboxState> {
    let events = host.stored_events(id, 0).unwrap();
    let states = events.into_iter().filter(|e| e.kind == "sandbox_state");
    states
        .map(|e| serde_json::from_value(e.payload).unwrap())
        .collect()
}

/// `session.info` and the last event say the same.
fn state(host: &SessionHost, id: &str) -> SandboxState {
    let info = host.info(id).unwrap();
    assert_eq!(announced(host, id).last(), Some(&info.sandbox));
    assert_eq!(info.options.sandbox, info.sandbox.mode);
    info.sandbox
}

fn may_run_outside() -> SettingsChange {
    SettingsChange {
        interactive: Some(true),
        ..SettingsChange::default()
    }
}

fn wrote(path: &Path) -> bool {
    path.exists()
}

#[tokio::test]
async fn a_session_says_what_confines_its_commands_and_that_is_what_they_meet() {
    let world = World::new();
    let calls = [
        "ws/in",
        "beside/out",
        "beside/out",
        "beside/out",
        "beside/out",
    ];
    let calls = calls.iter().map(|name| world.touch(name)).collect();
    let host = world.host(calls, SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_owned();
    assert_eq!(host.stored_events(&id, 0).unwrap()[0].kind, "sandbox_state");
    let now = state(&host, &id);
    assert_eq!(now.mode, SandboxMode::Workspace);
    if !confined_here("a_session_says_what_confines_its_commands") {
        assert_eq!(now.files, FilesConfinement::NotEnforced);
        assert!(now.reason.is_some() && now.write_roots.is_empty());
        let (confinement, _) = turn(&session).await;
        assert_eq!(confinement["files"], "not_enforced");
        return;
    }
    assert_eq!(now.files, FilesConfinement::Enforced);
    let ws = world.at("ws").to_string_lossy().into_owned();
    assert_eq!(now.write_roots, std::slice::from_ref(&ws));
    let (confinement, _) = turn(&session).await;
    assert_eq!(
        confinement,
        json!({"files": "enforced", "network": now.network})
    );
    assert!(wrote(&world.at("ws/in")));
    let (_, result) = turn(&session).await;
    assert!(!wrote(&world.at("beside/out")), "{result}");
    assert_eq!(announced(&host, &id).len(), 1);

    // the option of a running session holds for its next command
    session
        .set_config("sandbox", json!("workspace_network"))
        .unwrap();
    let now = state(&host, &id);
    assert_eq!(now.network, NetworkConfinement::Allowed);
    assert_eq!(turn(&session).await.0["network"], "allowed");
    assert!(!wrote(&world.at("beside/out")));

    // set to what it is, it says nothing new
    session
        .set_config("sandbox", json!("workspace_network"))
        .unwrap();
    assert_eq!(announced(&host, &id).len(), 2);

    // a folder that is added is one they write in, and stops being one
    let beside = world.at("beside").to_string_lossy().into_owned();
    session.state.lock().folders.push(beside.clone());
    session.sandbox_changed();
    assert_eq!(state(&host, &id).write_roots, [beside, ws]);
    turn(&session).await;
    assert!(wrote(&world.at("beside/out")));
    std::fs::remove_file(world.at("beside/out")).unwrap();
    session.state.lock().folders.clear();
    session.sandbox_changed();
    assert_eq!(state(&host, &id).write_roots.len(), 1);
    turn(&session).await;
    assert!(!wrote(&world.at("beside/out")));
}

#[tokio::test]
async fn a_loaded_session_is_confined_as_it_was_and_says_so_only_when_that_changed() {
    let world = World::new();
    let host = world.host(vec![], SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_owned();
    session
        .set_config("sandbox", json!("workspace_network"))
        .unwrap();
    session.close().await;
    drop((session, host));

    // the same process options: what the client chose holds, and there is nothing to say
    let host = world.host(vec![world.touch("beside/out")], SandboxMode::Workspace);
    let info = host.info(&id).unwrap();
    assert_eq!(info.sandbox.mode, SandboxMode::WorkspaceNetwork, "not open");
    let session = host.load_session(&id, None).await.unwrap().session;
    assert_eq!(state(&host, &id), info.sandbox);
    assert_eq!(announced(&host, &id).len(), 2);
    if confined_here("a_loaded_session_is_confined_as_it_was") {
        assert_eq!(turn(&session).await.0["files"], "enforced");
        assert!(!wrote(&world.at("beside/out")));
    }
    session.close().await;
    drop((session, host));

    // a load that names a sandbox: it takes the place of the option
    let host = world.host(vec![world.touch("beside/out")], SandboxMode::Workspace);
    let options = LoadOptions {
        settings: SettingsChange {
            sandbox: Some(SandboxMode::Off),
            ..SettingsChange::default()
        },
        ..LoadOptions::default()
    };
    let session = host.load_session_with(&id, options).await.unwrap().session;
    let now = state(&host, &id);
    assert_eq!(
        (now.mode, now.files),
        (SandboxMode::Off, FilesConfinement::Off)
    );
    assert_eq!(announced(&host, &id).len(), 3);
    let chosen = session.config();
    assert_eq!(chosen[0].value, "off");
    assert_eq!(
        turn(&session).await.0,
        json!({"files": "off", "network": "off"})
    );
    assert!(wrote(&world.at("beside/out")));
}

#[tokio::test]
async fn two_sessions_at_once_are_each_confined_as_they_say() {
    let world = World::new();
    let first = world.host(vec![world.touch("beside/a")], SandboxMode::Workspace);
    let second = world.host(vec![world.touch("beside/b")], SandboxMode::Off);
    let a = first
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let b = second
        .start_session(SessionOptions::default())
        .await
        .unwrap();
    let ((of_a, _), (of_b, _)) = tokio::join!(turn(&a), turn(&b));
    assert_eq!(of_b, json!({"files": "off", "network": "off"}));
    assert!(wrote(&world.at("beside/b")));
    if confined_here("two_sessions_at_once_are_each_confined") {
        assert_eq!(of_a["files"], "enforced");
        assert!(!wrote(&world.at("beside/a")));
    }
}

#[tokio::test]
async fn a_command_runs_outside_only_when_it_was_let_out() {
    if !confined_here("a_command_runs_outside_only_when_it_was_let_out") {
        return;
    }
    let world = World::new();
    let mut outside = world.touch("beside/out");
    outside["unconfined"] = json!(true);
    outside["reason"] = json!("it writes beside the workspace");
    let mut calls = vec![outside.clone(); 3];
    calls.push(world.touch("ws/in"));
    let host = world.host(calls, SandboxMode::Workspace);
    let options = SessionOptions {
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let offers = || {
        let tools = world.offered.lock().clone();
        serde_json::to_string(&tools)
            .unwrap()
            .contains("\"unconfined\"")
    };
    // asking alone lets nothing out
    let (_, result) = turn(&session).await;
    assert!(offers(), "the model is told that it may ask");
    assert!(!wrote(&world.at("beside/out")), "{result}");
    // allowed: it runs outside, once, and says so
    session.let_command_out(&outside);
    let (confinement, result) = turn(&session).await;
    assert_eq!(confinement, json!({"files": "off", "network": "off"}));
    assert!(wrote(&world.at("beside/out")), "{result}");
    std::fs::remove_file(world.at("beside/out")).unwrap();
    turn(&session).await;
    assert!(!wrote(&world.at("beside/out")));
    // what was let out and did not run is taken back at the end of a turn
    session.let_command_out(&outside);
    turn(&session).await;
    assert!(!session.sandbox_lets_out(&outside));
}

#[tokio::test]
async fn a_session_that_may_not_run_outside_does_not_offer_it() {
    let world = World::new();
    let host = world.host(vec![world.touch("ws/in")], SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    session.state.lock().unconfined_allowed = false;
    session.sandbox_changed();
    turn(&session).await;
    let tools = serde_json::to_string(&*world.offered.lock()).unwrap();
    assert!(
        tools.contains("bash") && !tools.contains("\"unconfined\""),
        "{tools}"
    );
}

/// A tool of another kind, one of an application named `bash` included, says nothing of a confinement ish does not give.
#[tokio::test]
async fn only_the_sessions_own_bash_says_what_confines_it() {
    for (name, arguments) in [
        ("read", json!({"path": "a"})),
        ("bash", json!({"command": "ls"})),
    ] {
        let model = ScriptModel::new(vec![response(None, vec![call("c", name, arguments)])]);
        let tool = super::tests::FixedTool::new(name, true, "ok");
        let (host, _) = host_with(TestFactory::new(model, vec![tool]));
        let session = host.start_session(SessionOptions::default()).await.unwrap();
        assert_eq!(turn(&session).await.0, Value::Null, "{name}");
    }
}

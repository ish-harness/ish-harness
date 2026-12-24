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

struct Offered(Arc<dyn crate::models::ModelBackend>, Arc<Mutex<Vec<Value>>>);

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
        // not std's form of it: a shell on Windows does not read `\\?\C:\...`
        let dir = ish_data_plane::paths::canonicalize(self.dir.path()).unwrap();
        name.split('/').fold(dir, |path, part| path.join(part))
    }

    /// A host over the world's store whose model calls `bash` with each of `calls` in a turn of its own.
    fn host(&self, calls: Vec<Value>, sandbox: SandboxMode) -> SessionHost {
        let bash = ish_caps::LocalSandbox::new(&self.at("ws").to_string_lossy());
        self.host_of(bash, calls, sandbox)
    }

    /// The same with the `bash` of `tools`.
    fn host_of(
        &self,
        tools: ish_caps::LocalSandbox,
        calls: Vec<Value>,
        sandbox: SandboxMode,
    ) -> SessionHost {
        let bash = tools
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
    turn_asked(session, |_| {}).await
}

/// [`turn`], where `meanwhile` gets the id of a call that waits for permission before it is allowed.
async fn turn_asked(session: &Arc<Session>, meanwhile: impl Fn(&str)) -> (Value, String) {
    turn_answered(session, "allow_once", meanwhile).await
}

/// [`turn_asked`] with what the user answers.
async fn turn_answered(
    session: &Arc<Session>,
    answer: &str,
    meanwhile: impl Fn(&str),
) -> (Value, String) {
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            meanwhile(event.payload["tool_call_id"].as_str().unwrap());
            let request = event.payload["request_id"].as_str().unwrap();
            session.answer_permission(request, answer).unwrap();
        }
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

/// Whether the model was told that a command may ask to run outside.
fn offers(world: &World) -> bool {
    let tools = world.offered.lock().clone();
    serde_json::to_string(&tools)
        .unwrap()
        .contains("\"unconfined\"")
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
async fn a_command_runs_outside_only_when_its_call_was_let_out() {
    if !confined_here("a_command_runs_outside_only_when_its_call_was_let_out") {
        return;
    }
    let world = World::new();
    let mut outside = world.touch("beside/out");
    outside["unconfined"] = json!(true);
    outside["reason"] = json!("it writes beside the workspace");
    let host = world.host(vec![outside.clone(); 4], SandboxMode::Workspace);
    let options = SessionOptions {
        mode: Some("ask".into()),
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    // a no lets nothing out
    let (_, result) = turn_answered(&session, "reject_once", |_| {}).await;
    assert!(offers(&world), "the model is told that it may ask");
    assert!(!wrote(&world.at("beside/out")), "{result}");
    // allowed: it runs outside and says so
    let (confinement, result) = turn(&session).await;
    assert_eq!(confinement, json!({"files": "off", "network": "off"}));
    assert!(wrote(&world.at("beside/out")), "{result}");
    // what was let out and did not run is taken back at the end of a turn
    turn_answered(&session, "reject_once", |_| {
        session.let_command_out("c9", &outside)
    })
    .await;
    assert!(!session.sandbox_lets_out("c9", &outside));
}

/// A cancel while the user is asked whether a command may run outside: it does not run, nothing stays let out, and the
/// next turn asks again.
#[tokio::test]
async fn a_cancel_while_a_command_asks_to_run_outside_lets_nothing_out() {
    if !confined_here("a_cancel_while_a_command_asks_to_run_outside_lets_nothing_out") {
        return;
    }
    let world = World::new();
    let mut outside = world.touch("beside/out");
    outside["unconfined"] = json!(true);
    outside["reason"] = json!("it writes beside the workspace");
    let host = world.host(vec![outside.clone(); 2], SandboxMode::Workspace);
    let options = SessionOptions {
        mode: Some("ask".into()),
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    // The turn between them gets the answer that the model has for the end of the first.
    for expected in ["cancelled", "end_turn", "cancelled"] {
        let mut turn = session.prompt(text("go")).await.unwrap();
        let (mut asked, mut stop) = (None, Value::Null);
        while let Some(event) = turn.next().await {
            if event.kind == "permission_requested" {
                asked = event.payload_str("tool_call_id").map(str::to_owned);
                session.cancel();
            }
            if event.kind == "turn_end" {
                stop = event.payload["stop_reason"].clone();
            }
        }
        assert_eq!(stop, expected);
        assert_eq!(asked.is_some(), expected == "cancelled");
        if let Some(call) = asked {
            assert!(!session.sandbox_lets_out(&call, &outside));
        }
        assert!(!wrote(&world.at("beside/out")));
    }
    let pending = host.info(session.id()).unwrap().pending;
    assert!(pending.permissions.is_empty());
}

/// A change while a call waits holds for the next call: this one runs as its `tool_start` said.
#[tokio::test]
async fn a_change_between_the_start_of_a_call_and_its_command_does_not_reach_it() {
    if !confined_here("a_change_between_the_start_of_a_call_and_its_command") {
        return;
    }
    let world = World::new();
    let calls = ["beside/a", "beside/b", "beside/c"].map(|name| world.touch(name));
    let host = world.host(calls.to_vec(), SandboxMode::Workspace);
    let options = SessionOptions {
        mode: Some("ask".into()),
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let set = |mode: &str| drop(session.set_config("sandbox", json!(mode)).unwrap());
    let (confinement, result) = turn_asked(&session, |_| set("off")).await;
    assert_eq!(confinement["files"], "enforced");
    assert!(!wrote(&world.at("beside/a")), "{result}");
    let (confinement, _) = turn_asked(&session, |_| set("workspace")).await;
    assert_eq!(confinement["files"], "off");
    assert!(wrote(&world.at("beside/b")));
    let (confinement, _) = turn_asked(&session, |_| {}).await;
    assert_eq!(confinement["files"], "enforced");
    assert!(!wrote(&world.at("beside/c")));
}

/// What a folder holds changes without a word to the session: the next turn says it, and `info` only what was said.
#[tokio::test]
async fn a_turn_says_first_what_confines_its_commands_now() {
    let world = World::new();
    let host = world.host(vec![world.touch("ws/in")], SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_owned();
    if !confined_here("a_turn_says_first_what_confines_its_commands_now") {
        return;
    }
    let before = state(&host, &id);
    let beside = world.at("beside").to_string_lossy().into_owned();
    session.state.lock().folders.push(beside);
    assert_eq!(state(&host, &id), before);
    turn(&session).await;
    assert_eq!(state(&host, &id).write_roots.len(), 2);
    let kinds = host.stored_events(&id, 0).unwrap();
    let kinds: Vec<&str> = kinds.iter().take(5).map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "sandbox_state",
            "turn_start",
            "checkpoint_created",
            "session_info_changed",
            "sandbox_state"
        ]
    );
    // and again when it is asked to
    session.say_sandbox_again();
    let said = announced(&host, &id);
    assert_eq!((said.len(), &said[1]), (3, &said[2]));
}

/// A session loaded in another folder writes there and no longer where it did.
#[tokio::test]
async fn a_session_that_moved_no_longer_writes_where_it_was() {
    if !confined_here("a_session_that_moved_no_longer_writes_where_it_was") {
        return;
    }
    let world = World::new();
    let host = world.host(vec![world.touch("beside/out"); 2], SandboxMode::Workspace);
    let cwd = |name: &str| Some(world.at(name).to_string_lossy().into_owned());
    let options = SessionOptions {
        cwd: cwd("beside"),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    turn(&session).await;
    assert!(wrote(&world.at("beside/out")));
    std::fs::remove_file(world.at("beside/out")).unwrap();
    let options = LoadOptions {
        cwd: cwd("ws"),
        ..LoadOptions::default()
    };
    host.load_session_with(session.id(), options).await.unwrap();
    let (_, result) = turn(&session).await;
    assert!(!wrote(&world.at("beside/out")), "{result}");
}

/// Both are needed: the session allows it, and somebody can answer.
#[tokio::test]
async fn a_session_that_may_not_run_outside_does_not_offer_it() {
    let world = World::new();
    let mut outside = world.touch("ws/in");
    outside["unconfined"] = json!(true);
    outside["reason"] = json!("to try");
    let host = world.host(vec![outside; 4], SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_owned();
    for (allowed, interactive) in [(true, false), (false, true), (true, true)] {
        session.state.lock().unconfined_allowed = allowed;
        let options = LoadOptions {
            settings: SettingsChange {
                interactive: Some(interactive),
                ..SettingsChange::default()
            },
            ..LoadOptions::default()
        };
        // (a load through the host makes the session the host's again)
        host.load_session_with(&id, options).await.unwrap();
        session.state.lock().unconfined_allowed = allowed;
        session.sandbox_changed();
        let (confinement, _) = turn_answered(&session, "reject_once", |_| {}).await;
        assert!(serde_json::to_string(&*world.offered.lock())
            .unwrap()
            .contains("bash"));
        let may = allowed && interactive && ish_caps::confine::status().files;
        assert_eq!(offers(&world), may, "{allowed} {interactive}");
        // one that cannot be let out does not run, so nothing is said of it
        assert_eq!(confinement.is_null(), !may, "{confinement}");
        assert!(!wrote(&world.at("ws/in")));
    }
}

/// A sandbox with confinement of its own keeps it, whatever the session says, and the call says that.
#[tokio::test]
async fn a_call_says_the_confinement_its_sandbox_has_of_its_own() {
    if !confined_here("a_call_says_the_confinement_its_sandbox_has_of_its_own") {
        return;
    }
    use ish_caps::os_sandbox::SandboxNetworkPolicy;
    let world = World::new();
    let own = ish_caps::confine::ConfinementSettings {
        network: SandboxNetworkPolicy::Allow,
        ..Default::default()
    };
    let sandbox = ish_caps::LocalSandbox::new(&world.at("ws").to_string_lossy());
    let calls = vec![world.touch("beside/out"); 2];
    let host = world.host_of(sandbox.with_confinement(own), calls, SandboxMode::Off);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let expected = json!({"files": "enforced", "network": "allowed"});
    assert_eq!(turn(&session).await.0, expected);
    session.set_config("sandbox", json!("workspace")).unwrap();
    let network = state(&host, session.id()).network;
    let expected = json!({"files": "enforced", "network": network});
    assert_eq!(turn(&session).await.0, expected);
    assert!(!wrote(&world.at("beside/out")));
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

/// What a client is told of a call's confinement and of the session's, and that `beside` was reached or not.
fn check_as_told(world: &World, confinement: &Value, sandbox: &Value, mode: &str) {
    assert_eq!(sandbox["mode"], mode);
    assert_eq!(confinement["files"], sandbox["files"]);
    assert_eq!(confinement["network"], sandbox["network"]);
    let out = world.at("beside/out");
    assert_eq!(wrote(&out), sandbox["files"] != "enforced", "{sandbox}");
    let _ = std::fs::remove_file(out);
}

/// Two sessions of one ACP client, each with a sandbox of its own, and one of them loaded again.
#[tokio::test]
async fn an_acp_client_sees_and_sets_the_sandbox_of_each_session() {
    use crate::acp::test_support::serve;
    let world = World::new();
    let host = world.host(vec![world.touch("beside/out"); 3], SandboxMode::Workspace);
    let client = serve(&host, Default::default());
    client.initialize(json!({})).await;
    let open = json!({"cwd": world.at("ws"), "mcpServers": []});
    let mut ids = Vec::new();
    for _ in 0..2 {
        let opened = client.request("session/new", open.clone()).await.unwrap();
        ids.push(opened["sessionId"].as_str().unwrap().to_string());
    }
    let (first, second) = (ids[0].clone(), ids[1].clone());
    let options = client
        .request(
            "session/set_config_option",
            json!({"sessionId": second, "configId": "sandbox", "value": "off"}),
        )
        .await
        .unwrap();
    assert_eq!(options["configOptions"][0]["currentValue"], "off");
    let info = |id: String| {
        let client = client.clone();
        async move {
            let answer = client.request("_ish/session/info", json!({"sessionId": id}));
            answer.await.unwrap()["sandbox"].clone()
        }
    };
    let confinement = |id: &str| {
        let updates = client.updates(id);
        let start = updates.iter().rfind(|u| u["sessionUpdate"] == "tool_call");
        let start = start.unwrap().to_string();
        let start: Value = serde_json::from_str(&start).unwrap();
        find(&start["_meta"], "confinement")
            .unwrap_or_else(|| panic!("no confinement in {start}"))
            .clone()
    };
    for (id, mode) in [(&first, "workspace"), (&second, "off")] {
        client.prompt(id, "go").await.unwrap();
        check_as_told(&world, &confinement(id), &info(id.clone()).await, mode);
    }
    // the change of the second between its turns
    let changes = client.session_events(&second);
    let last = changes.iter().rfind(|e| e["kind"] == "sandbox_state");
    assert_eq!(last.unwrap()["payload"], info(second.clone()).await);
    let loaded = json!({"sessionId": second, "cwd": world.at("ws"), "mcpServers": []});
    client
        .request("session/close", json!({"sessionId": second}))
        .await
        .unwrap();
    client.request("session/load", loaded).await.unwrap();
    client.prompt(&second, "go").await.unwrap();
    check_as_told(
        &world,
        &confinement(&second),
        &info(second.clone()).await,
        "off",
    );
    client.finish().await;
}

/// The member `name` anywhere in `value`.
fn find<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    match value {
        Value::Object(members) => members
            .get(name)
            .or_else(|| members.values().find_map(|value| find(value, name))),
        _ => None,
    }
}

/// The same through HTTP, where a client may turn the sandbox off only when the host's option says so.
#[tokio::test]
async fn an_http_client_sees_and_sets_the_sandbox_of_each_session() {
    use crate::http_api::tests::{create, drain, json as ask, request, serve_policy, sse};
    use crate::http_api::{ClientLimits, SessionApi};
    let world = World::new();
    let host = world.host(vec![world.touch("beside/out"); 3], SandboxMode::Workspace);
    let api = |allow_unconfined| {
        let limits = ClientLimits {
            allow_unconfined,
            ..ClientLimits::default()
        };
        SessionApi::new(host.clone(), serve_policy(), limits)
    };
    let (strict, open) = (api(false), api(true));
    let first = create(&strict, json!({})).await;
    let second = create(&open, json!({"sandbox": "off"})).await;
    let set = |id: &str, value: &str| {
        let body = json!({"key": "sandbox", "value": value});
        request("PATCH", &format!("/api/sessions/{id}/config"), Some(body))
    };
    let (status, refused) = ask(&strict, set(&first, "off")).await;
    assert_eq!((status, &refused["code"]), (403, &json!("forbidden")));
    let info = |id: &str| request("GET", &format!("/api/sessions/{id}"), None);
    let mut run = Vec::new();
    for (api, id, mode) in [(&strict, &first, "workspace"), (&open, &second, "off")] {
        run.push((api, id, mode));
    }
    // a load that names no sandbox keeps what the session had
    let load = request(
        "POST",
        &format!("/api/sessions/{second}/load"),
        Some(json!({})),
    );
    for (nr, (api, id, mode)) in run.into_iter().chain([(&open, &second, "off")]).enumerate() {
        if nr == 2 {
            host.close_session(&second).await.unwrap();
            let (status, body) = ask(&open, load.clone()).await;
            assert_eq!(status, 200, "{body}");
        }
        let prompt = format!("/api/sessions/{id}/prompt");
        let stream = sse(api, request("POST", &prompt, Some(json!({"text": "go"})))).await;
        let frames = drain(stream).await;
        let start = frames
            .iter()
            .find(|frame| frame.event.as_deref() == Some("tool_start"))
            .unwrap();
        let start: Value = serde_json::from_str(&start.data).unwrap();
        let (status, body) = ask(api, info(id)).await;
        assert_eq!(status, 200, "{body}");
        let confinement = &start["payload"]["confinement"];
        check_as_told(&world, confinement, &body["sandbox"], mode);
    }
}

/// Going back hides the events since the checkpoint: a `sandbox_state` among them is said again, so that what a client
/// shows of the session still says what confines its commands.
#[tokio::test]
async fn a_restore_that_hides_the_last_sandbox_state_says_it_again() {
    let world = World::new();
    let host = world.host(vec![world.touch("ws/in")], SandboxMode::Workspace);
    let session = host.start_session(SessionOptions::default()).await.unwrap();
    let id = session.id().to_owned();
    turn(&session).await;
    session.set_config("sandbox", json!("off")).unwrap();
    assert_eq!(announced(&host, &id).last().unwrap().mode, SandboxMode::Off);
    let before = host.stored_events(&id, 0).unwrap().len();
    let asked = serde_json::json!({"checkpoint_id": "cp-1", "restore": "conversation"});
    let members = asked.as_object().unwrap().clone();
    crate::session::call(&host, "session.restore_checkpoint", &id, members)
        .await
        .unwrap();
    let events = host.stored_events(&id, 0).unwrap();
    let after: Vec<&str> = events[before..].iter().map(|e| e.kind.as_str()).collect();
    assert!(after.contains(&"sandbox_state"), "{after:?}");
    assert_eq!(announced(&host, &id).last().unwrap(), &state(&host, &id));
}

/// A folder taken away during a turn is the turn's to its end, and no command's after it, also before the next turn.
#[tokio::test]
async fn a_folder_taken_away_during_a_turn_is_let_go_when_it_ends() {
    if !confined_here("a_folder_taken_away_during_a_turn_is_let_go_when_it_ends") {
        return;
    }
    let world = World::new();
    let host = world.host(vec![world.touch("ws/in")], SandboxMode::Workspace);
    let options = SessionOptions {
        mode: Some("ask".into()),
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let id = session.id().to_owned();
    let beside = world.at("beside").to_string_lossy().into_owned();
    session.add_folder(&beside).await.unwrap();
    assert_eq!(state(&host, &id).write_roots.len(), 2);
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            session.remove_folder(&beside).await.unwrap();
            assert_eq!(state(&host, &id).write_roots.len(), 2);
            let request = event.payload["request_id"].as_str().unwrap();
            session.answer_permission(request, "allow_once").unwrap();
        }
    }
    assert_eq!(state(&host, &id).write_roots.len(), 1);
}

/// Also where nothing told of the change: a folder that is gone by the end of a turn is no longer one to write in.
#[tokio::test]
async fn a_folder_that_is_gone_at_the_end_of_a_turn_is_let_go() {
    if !confined_here("a_folder_that_is_gone_at_the_end_of_a_turn_is_let_go") {
        return;
    }
    let world = World::new();
    let host = world.host(vec![world.touch("ws/in")], SandboxMode::Workspace);
    let options = SessionOptions {
        mode: Some("ask".into()),
        settings: may_run_outside(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let id = session.id().to_owned();
    let beside = world.at("beside");
    session.add_folder(&beside.to_string_lossy()).await.unwrap();
    turn_asked(&session, |_| {
        std::fs::rename(&beside, world.at("moved")).unwrap();
    })
    .await;
    assert_eq!(state(&host, &id).write_roots.len(), 1);
}

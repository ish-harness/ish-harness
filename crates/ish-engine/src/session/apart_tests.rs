//! A session whose agent works in containers: nothing of the folders is read, started or looked through on this machine
//! because of the project, and each event says that the sandbox is the engine's. The engine is a program that is not
//! there, so what a test finds on this machine was done here.

use super::tests::{asking, call, response, text, ScriptModel};
use super::*;
use ish_caps::backend::{
    ContainerOptions, ContainerPlaces, EngineKind, SeparateSandbox, SeparateSettings,
};
use ish_data_plane::events::{
    CoreEvent, RecordReason, RecordedFiles, RestoreRequest, RestoreScope, SandboxMode, UiErrorCode,
};
use ish_data_plane::types::ModelResponse;
use serde_json::json;
use std::path::Path;

/// A function of the application, which works on this machine: it writes `path`.
struct Writes(PathBuf);

#[async_trait]
impl ToolBackend for Writes {
    fn name(&self) -> &str {
        "store"
    }
    fn description(&self) -> &str {
        "writes a file"
    }
    async fn call(&self, _: Value) -> Result<String, String> {
        std::fs::write(&self.0, "stored").map_err(|error| error.to_string())?;
        Ok("stored it".into())
    }
}

struct Place {
    _dir: tempfile::TempDir,
    root: PathBuf,
    model: Arc<ScriptModel>,
    host: SessionHost,
}

fn sandbox(root: &Path) -> SeparateSandbox {
    let mut options = ContainerOptions::new("img:1");
    options.mount_workspace = true;
    let places = ContainerPlaces::new(options, &[]).unwrap().with_engine(
        EngineKind::Docker,
        root.join("no-engine"),
        root.join("records"),
    );
    let settings = SeparateSettings {
        working_dir: "/workspace".into(),
        default_timeout: None,
        folders: Vec::new(),
    };
    SeparateSandbox::new(Arc::new(places), settings).unwrap()
}

/// The two forms: one container with the session's folder mounted, and two containers.
const FORMS: [usize; 2] = [1, 2];

/// `project` is the session's folder and `data` holds ish's own files, with `settings` in the user's one.
fn place(containers: usize, script: Vec<ModelResponse>, settings: Value) -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    for folder in ["project/.ish", "data"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join("data/settings.json"), settings.to_string()).unwrap();
    let sandboxes: Vec<_> = (0..containers).map(|_| sandbox(&root)).collect();
    let model = ScriptModel::new(script);
    let (answers, own) = (model.clone(), sandboxes.clone());
    let files = match containers {
        1 => SessionFiles::Sandbox(sandboxes[0].clone()),
        _ => SessionFiles::Several(sandboxes.clone()),
    };
    let (in_run, stored) = (files.clone(), root.join("project/stored.txt"));
    let mut factory = FnSessionFactory::new(move |_| {
        let mut tools = own[0].coding_tools(&Default::default()).tools;
        tools.push(Arc::new(Writes(stored.clone())));
        Ok(TurnAgent {
            model: answers.clone(),
            tools,
            config: crate::RunnerConfig {
                files: in_run.clone(),
                ..Default::default()
            },
            system_prompt: None,
            host: None,
        })
    });
    factory.files = files;
    factory.settings = SessionSettings {
        settings_files: true,
        ..SessionSettings::default()
    };
    factory.options = vec![ConfigOption {
        key: "planner".into(),
        name: "Planner".into(),
        description: String::new(),
        value_type: "bool".into(),
        value: json!(false),
        allowed_values: Vec::new(),
        category: None,
    }];
    let store = SessionStore::open(&root.join("data/sessions.db")).unwrap();
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(store),
        factory: Arc::new(factory),
        jobs: SandboxJobs::new(SupervisedJobs::new(), sandboxes),
    });
    Place {
        _dir: dir,
        root,
        model,
        host,
    }
}

fn uses(tool: &str, arguments: Value) -> Vec<ModelResponse> {
    vec![
        response(None, vec![call("c1", tool, arguments)]),
        response(Some("done"), vec![]),
    ]
}

impl Place {
    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    fn write(&self, name: &str, value: &Value) {
        std::fs::write(self.root.join(name), value.to_string()).unwrap();
    }

    async fn session(&self, mode: &str) -> Arc<Session> {
        let options = SessionOptions {
            mode: Some(mode.into()),
            cwd: Some(self.project().to_string_lossy().into_owned()),
            settings: asking(),
            ..SessionOptions::default()
        };
        self.host.start_session(options).await.unwrap()
    }
}

/// The events of one turn, whose requests get `reject`.
async fn turn(session: &Arc<Session>) -> Vec<CoreEvent> {
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            let id = event.payload_str("request_id").unwrap();
            let options = event.payload["options"].as_array().unwrap();
            let last = options.last().unwrap()["option_id"].as_str().unwrap();
            session.answer_permission(id, last).unwrap();
        }
        events.push(event);
    }
    events
}

fn of<'a>(events: &'a [CoreEvent], kind: &str) -> Vec<&'a Value> {
    let events = events.iter().filter(|event| event.kind == kind);
    events.map(|event| &event.payload).collect()
}

/// `settings/resolve.rs`: the project's file sets no option, and there is no folder to trust.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_file_of_the_project_is_not_read() {
    for form in FORMS {
        let place = place(form, vec![], json!({}));
        // Even one that cannot be used changes nothing.
        place.write(
            "project/.ish/settings.json",
            &json!({"planner": true, "sandbox": "off"}),
        );
        let session = place.session("auto").await;
        let options = session.config();
        let planner = options.iter().find(|option| option.key == "planner");
        assert_eq!(planner.unwrap().value, json!(false));
        assert!(session.trust().await.unwrap().is_empty());
        std::fs::write(place.root.join("project/.ish/settings.json"), "no json").unwrap();
        turn(&session).await;
        place.session("auto").await;
    }
}

/// `session/user_hooks.rs`: no program of the project is started, and the user's own starts in no folder of the session.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hook_of_the_project_starts_and_the_users_own_starts_elsewhere() {
    for form in FORMS {
        let place = place(form, uses("store", json!({})), json!({}));
        let hook = |script: String| json!({"hooks": [{"event": "before_tool", "command": ["/bin/sh", "-c", script]}]});
        let (bad, good) = (place.root.join("bad"), place.root.join("good"));
        let project = hook(format!("touch '{}'", bad.display()));
        place.write("project/.ish/settings.json", &project);
        let user = hook(format!("pwd -P > '{}'", good.display()));
        place.write("data/settings.json", &user);
        let session = place.session("auto").await;
        let events = turn(&session).await;
        assert_eq!(of(&events, "tool_end").len(), 1);
        assert!(!bad.exists());
        if form == 1 {
            let started = std::fs::read_to_string(&good).expect("the user's hook ran");
            assert!(started
                .trim()
                .starts_with(place.root.join("data").to_str().unwrap()));
        } else {
            let started = std::fs::read_to_string(&good).unwrap_or_default();
            assert!(!started
                .trim()
                .starts_with(place.project().to_str().unwrap()));
        }
    }
}

/// `session/in_force.rs`: the agent's own sandbox holds in every mode, whatever the user's file has for each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sandbox_of_the_agent_holds_in_every_mode() {
    for form in FORMS {
        let settings = json!({"sandbox": {"auto": "off", "ask": "workspace_network"}});
        let place = place(form, Vec::new(), settings);
        let session = place.session("ask").await;
        let holds = || {
            let config = session.config();
            let option = config.into_iter().find(|option| option.key == "sandbox");
            (option.unwrap().value, session.sandbox_state().mode)
        };
        let before = holds();
        assert!(before.1.is_apart(), "{before:?}");
        for mode in ["auto", "plan", "ask"] {
            session.set_mode(mode).unwrap();
            assert_eq!(holds(), before, "{form} {mode}");
        }
    }
}

/// `session/rules.rs`: a rule of the project decides nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rules_of_the_project_do_not_count() {
    for form in FORMS {
        let place = place(form, uses("store", json!({})), json!({}));
        let rules = json!({"rules": [{"kind": "app_tool", "tool": "store", "effect": "reject"}]});
        place.write("project/.ish/settings.json", &rules);
        let events = turn(&place.session("auto").await).await;
        assert!(place.project().join("stored.txt").exists(), "{events:?}");
        assert!(of(&events, "permission_requested").is_empty());
    }
}

/// `session/gate/decide.rs`: no path is judged on this machine, so no rule of the user lets a command through, and one
/// that rejects some makes every command a question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_is_asked_about_and_not_matched_by_rules() {
    for form in FORMS {
        let rule =
            |effect: &str| json!({"kind": "command_prefix", "words": ["ls"], "effect": effect});
        let cases = [("ask", "allow"), ("auto", "reject")];
        for (mode, effect) in cases {
            let settings = json!({"rules": [rule(effect)]});
            let place = place(form, uses("bash", json!({"command": "ls"})), settings);
            let events = turn(&place.session(mode).await).await;
            assert_eq!(
                of(&events, "permission_requested").len(),
                1,
                "{mode} {effect}"
            );
        }
    }
}

/// `ish-caps/change_preview.rs`: the question about a file does not show what this machine has under its name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_shows_nothing_of_this_machines_file() {
    for form in FORMS {
        let asks = json!({"path": "notes.txt", "content": "new"});
        let place = place(form, uses("write", asks), json!({}));
        std::fs::write(place.project().join("notes.txt"), "only-on-this-machine").unwrap();
        let events = turn(&place.session("ask").await).await;
        assert_eq!(of(&events, "permission_requested").len(), 1);
        let said = format!("{events:?}");
        assert!(!said.contains("only-on-this-machine"), "{said}");
    }
}

/// `changes/`: files are recorded only in a folder of this machine the container has writable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_are_recorded_only_where_a_folder_is_mounted() {
    for form in FORMS {
        let place = place(form, uses("store", json!({})), json!({}));
        let session = place.session("auto").await;
        turn(&session).await;
        let list = session.checkpoints().await.unwrap();
        let stored = place.project().join("stored.txt");
        assert!(stored.exists());
        // As in every session: a file that is new since a command goes only when it is named.
        let restore = |paths: Option<Vec<String>>| RestoreRequest {
            restore: RestoreScope::Files,
            include_command_changes: true,
            paths,
        };
        let named = Some(vec![stored.to_string_lossy().into_owned()]);
        let id = list.checkpoints[0].checkpoint_id.clone();
        if form == 1 {
            assert_eq!((list.files, list.reason), (RecordedFiles::Available, None));
            assert_eq!(session.recorded_folders(&[]), [place.project()]);
            let restored = session.restore_checkpoint(&id, restore(None)).await;
            assert_eq!(restored.unwrap().files.unwrap().left.len(), 1);
            assert!(stored.exists());
            let restored = session.restore_checkpoint(&id, restore(named)).await;
            assert!(!stored.exists(), "{restored:?}");
        } else {
            assert_eq!(list.files, RecordedFiles::Unavailable);
            assert_eq!(list.reason, Some(RecordReason::Sandbox));
            assert!(session.recorded_folders(&[]).is_empty());
            let refused = session.restore_checkpoint(&id, restore(named)).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.details["reason"], "sandbox");
            assert!(stored.exists());
        }
    }
}

/// Every event names the engine as what confines the command, also when it cannot run it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_events_say_that_the_sandbox_is_the_engines() {
    for form in FORMS {
        let command = json!({"command": "echo x > ran-here"});
        let place = place(form, uses("bash", command), json!({}));
        let session = place.session("auto").await;
        turn(&session).await;
        let events = place.host.stored_events(session.id(), 0).unwrap();
        let states = of(&events, "sandbox_state");
        assert_eq!(states[0]["mode"], json!(SandboxMode::Container));
        assert_eq!(
            (&states[0]["files"], &states[0]["network"]),
            (&json!("delegated"), &json!("delegated"))
        );
        let started = of(&events, "tool_start");
        let delegated = json!({"files": "delegated", "network": "delegated"});
        assert_eq!(started[0]["confinement"], delegated);
        assert!(!place.project().join("ran-here").exists());
        assert_eq!(
            place.model.seen.lock().len(),
            1,
            "the run ends without an engine"
        );
    }
}

/// `session/commands.rs`: `/undo` says that no file went back, and none did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_without_a_mounted_folder_changes_no_file() {
    let place = place(2, uses("store", json!({})), json!({}));
    let settings = SettingsChange {
        commands: Some(true),
        ..asking()
    };
    let options = SessionOptions {
        cwd: Some(place.project().to_string_lossy().into_owned()),
        settings,
        ..SessionOptions::default()
    };
    let session = place.host.start_session(options).await.unwrap();
    turn(&session).await;
    let mut undo = session.prompt(text("/undo")).await.unwrap();
    let mut said = String::new();
    while let Some(event) = undo.next().await {
        said.push_str(&event.payload.to_string());
    }
    assert!(said.contains("sandbox"), "{said}");
    assert!(place.project().join("stored.txt").exists());
}

/// Hooks, servers and rules come from ish's own files: no container gets them in a folder it can change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_with_ishs_own_files_is_not_mounted_writable() {
    for form in FORMS {
        let place = place(form, vec![], json!({}));
        let names = |error: UiError, mount: &Path| {
            assert_eq!(error.code, UiErrorCode::InvalidArgument, "{error:?}");
            assert!(error.message.contains(mount.to_str().unwrap()), "{error:?}");
        };
        // The store, the settings and the copies of the hooks lie under the first, the copies alone in the second.
        let copies = place.root.join("data/hook-files/one");
        std::fs::create_dir_all(&copies).unwrap();
        let start = |folder: &Path, files: bool| {
            let mut options = SessionOptions {
                cwd: Some(folder.to_string_lossy().into_owned()),
                ..SessionOptions::default()
            };
            options.settings.settings_files = Some(files);
            place.host.start_session(options)
        };
        for (folder, files) in [(&place.root, true), (&place.root, false), (&copies, true)] {
            names(start(folder, files).await.err().expect("refused"), folder);
        }
        let session = start(&place.project(), true).await.unwrap();
        let id = session.id().to_string();
        session.close().await;
        let load = LoadOptions {
            cwd: Some(place.root.to_string_lossy().into_owned()),
            ..LoadOptions::default()
        };
        let refused = place.host.load_session_with(&id, load).await;
        names(refused.err().expect("refused"), &place.root);
        place.host.load_session(&id, None).await.unwrap();
    }
}

/// `session/gate/ask.rs`: an application's tool acts on this machine, so a rule about it counts as it does there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_about_a_tool_by_its_name_counts() {
    for form in FORMS {
        for (tool, effect, asked, reason) in [
            ("store", "reject", 0, "Refused by a rule"),
            ("store", "ask", 1, "Permission denied"),
            ("other", "reject", 0, "stored it"),
        ] {
            let rule = json!({"kind": "app_tool", "tool": tool, "effect": effect});
            let place = place(form, uses("store", json!({})), json!({"rules": [rule]}));
            let events = turn(&place.session("auto").await).await;
            assert_eq!(of(&events, "permission_requested").len(), asked, "{effect}");
            let ended = json!(of(&events, "tool_end")).to_string();
            let stored = place.project().join("stored.txt").exists();
            assert_eq!(stored, tool == "other", "{effect}: {ended}");
            if asked == 0 {
                assert!(ended.contains(reason), "{effect}: {ended}");
            }
        }
    }
}

/// The user is told which of their programs the container does not hold.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_names_the_servers_and_hooks_of_this_machine() {
    let sh = |script: &str| json!(["/bin/sh", "-c", script]);
    let settings = json!({
        "hooks": [
            {"event": "before_tool", "command": sh("true")},
            {"id": "tidy", "event": "turn_end", "command": sh("true")}
        ],
        "mcp_servers": [{"name": "deploy", "command": "/bin/sh", "args": ["-c", "exit 1"]}]
    });
    for form in FORMS {
        let place = place(form, vec![], settings.clone());
        let session = place.session("auto").await;
        let here = [
            "MCP server 'deploy' runs on this machine, not in the sandbox",
            "hook '/bin/sh' (before_tool) runs on this machine, not in the sandbox",
            "hook 'tidy' (turn_end) runs on this machine, not in the sandbox",
        ];
        assert_eq!(session.programs_here(), here);
        let status = session.status_text();
        for line in here {
            assert!(status.contains(&format!("- {line}")), "{status}");
        }
    }
}

/// `session/mod.rs`: the container of an open session has the folder it was opened with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_session_is_not_loaded_with_another_folder() {
    let place = place(1, vec![], json!({}));
    let other = place.root.join("other");
    std::fs::create_dir(&other).unwrap();
    let session = place.session("auto").await;
    let id = session.id().to_string();
    let load = |folder: &Path| {
        let options = LoadOptions {
            cwd: Some(folder.to_string_lossy().into_owned()),
            ..LoadOptions::default()
        };
        place.host.load_session_with(&id, options)
    };
    let mounted = || place.host.info(&id).unwrap().sandbox.write_roots;
    let before = mounted();
    assert_eq!(before, [place.project().to_string_lossy()]);
    let refused = load(&other).await.err().expect("refused");
    assert_eq!(refused.details["reason"], "container_started");
    assert_eq!(mounted(), before);
    load(&place.project()).await.unwrap();
    session.close().await;
    load(&other).await.unwrap();
    assert_eq!(mounted(), [other.to_string_lossy()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telling_of_a_stored_session_makes_no_folder_for_hooks() {
    for form in FORMS {
        let place = place(form, vec![], json!({}));
        let session = place.session("auto").await;
        let id = session.id().to_string();
        session.close().await;
        let copies = place.root.join("data/hook-files");
        std::fs::remove_dir_all(&copies).unwrap();
        place.host.info(&id).unwrap();
        assert!(!copies.exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telling_of_a_stored_session_registers_no_folder_for_the_process() {
    use ish_caps::own_program::commands_can_change;
    for form in FORMS {
        let place = place(form, vec![], json!({}));
        let session = place.session("auto").await;
        let id = session.id().to_string();
        session.close().await;
        std::fs::remove_dir_all(place.root.join("data/hook-files")).unwrap();
        // ish's own folder: no command writes in it
        let own = place.root.join("data/settings.json");
        assert!(!commands_can_change(&own));
        place.host.info(&id).unwrap();
        assert!(!commands_can_change(&own), "a look registered the folder");
    }
}

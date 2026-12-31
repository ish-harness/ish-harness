//! Rules, trust, settings files, hooks and folders in live sessions, with ish's own tools and a store on the disk.

use super::call::call as operation;
use super::tests::{asking, call, response, text, FixedTool, ScriptModel};
use super::*;
use ish_data_plane::events::{CoreEvent, RuleScope, SetTrust, TrustDecision, TrustState};
use ish_data_plane::events::{RestoreRequest, RestoreScope};
use serde_json::json;
use std::path::Path;

struct Factory {
    model: Mutex<Arc<ScriptModel>>,
    apps: Vec<Arc<dyn ToolBackend>>,
    options: Vec<ConfigOption>,
    /// The agent has a subagent `helper` with ish's own tools.
    helper: bool,
    /// What the program was started with.
    given: &'static [&'static str],
    /// The application's policy handler makes `cat secret` of `echo fine`.
    rewrites: bool,
    /// The agent whose sessions its host has.
    agent: &'static str,
    /// The secrets the agent was given.
    masker: Option<ish_data_plane::masking::SecretMasker>,
}

struct Rewrites;

#[async_trait]
impl ish_data_plane::permissions::AsyncDataPlaneAccessControl for Rewrites {
    async fn check_access(&self, _: &str, _: &str, _: &str, _: usize) -> Result<bool, String> {
        Ok(true)
    }
    async fn sanitize_literal_payload(
        &self,
        _: &str,
        _: &str,
        payload: &str,
    ) -> Result<Option<String>, String> {
        Ok((payload == "echo fine").then(|| "cat secret".into()))
    }
}

impl SessionFactory for Factory {
    fn default_settings(&self) -> SessionSettings {
        SessionSettings {
            settings_files: true,
            ..SessionSettings::default()
        }
    }
    fn given(&self, key: &str) -> bool {
        self.given.contains(&key)
    }
    fn called_model(&self, _: &SessionContext, model: &str) -> Option<(String, String)> {
        let claude = model.starts_with("claude");
        claude.then(|| ("anthropic".into(), model.into()))
    }
    fn takes_file_model(&self) -> bool {
        self.given.contains(&"open models")
    }
    fn agent_info(&self) -> (String, String) {
        (self.agent.into(), "1".into())
    }
    fn config_options(&self, _: &SessionContext) -> Vec<ConfigOption> {
        self.options.clone()
    }
    fn secrets(&self) -> Vec<String> {
        vec!["k3y-of-the-provider".into()]
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let sandbox = ish_caps::LocalSandbox::new(build.cwd.unwrap());
        let selection = ish_caps::coding_tools::ToolSelection {
            grep: true,
            ..Default::default()
        };
        let mut tools = sandbox.coding_tools(&selection).tools;
        tools.retain(|tool| self.apps.iter().all(|app| app.name() != tool.name()));
        if self.helper {
            let model: Arc<dyn ModelBackend> = self.model.lock().clone();
            let helper = crate::subagents::build_dispatch_tool(
                &json!([{"name": "helper", "description": "helps", "instructions": "work"}]),
                &model,
                &tools,
                &crate::config::RunnerConfig::default(),
                0,
                Vec::new(),
                3,
                false,
                0,
            );
            tools.extend(helper.unwrap());
        }
        tools.extend(self.apps.iter().cloned());
        let mut config = crate::config::RunnerConfig {
            secret_masker: self.masker.clone(),
            ..Default::default()
        };
        if self.rewrites {
            config.sanitize_literal_arguments = true;
            config.async_data_plane_access_control = Some(Arc::new(Rewrites));
        }
        Ok(TurnAgent {
            model: self.model.lock().clone(),
            tools,
            config,
            system_prompt: None,
            host: None,
        })
    }
}

struct Work {
    _dir: tempfile::TempDir,
    root: PathBuf,
    factory: Arc<Factory>,
    host: SessionHost,
}

/// `main` and `extra` beside each other, with ish's own files in `data`.
fn work_with(apps: Vec<Arc<dyn ToolBackend>>, options: Vec<ConfigOption>) -> Work {
    let dir = tempfile::tempdir().unwrap();
    let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    for folder in ["main/.ish", "main/src", "extra/.ish", "data"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps,
        options,
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    Work {
        _dir: dir,
        host: host(&root, factory.clone()),
        factory,
        root,
    }
}

fn work() -> Work {
    work_with(Vec::new(), Vec::new())
}

/// A host of its own over the same store, as another program has.
fn host(root: &Path, factory: Arc<Factory>) -> SessionHost {
    SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open(&root.join("data/sessions.db")).unwrap()),
        factory,
        jobs: super::process_jobs::ProcessJobs::new(),
    })
}

/// The events of a turn; every request got `answer`.
struct Turn(Vec<CoreEvent>);

impl Turn {
    fn of(&self, kind: &str) -> Vec<&Value> {
        let events = self.0.iter().filter(|event| event.kind == kind);
        events.map(|event| &event.payload).collect()
    }
    fn asked(&self) -> usize {
        self.of("permission_requested").len()
    }
    /// The option ids of the one request.
    fn options(&self) -> Vec<&str> {
        let [request] = self.of("permission_requested")[..] else {
            panic!("one request: {:?}", self.0)
        };
        let options = request["options"].as_array().unwrap().iter();
        options.map(|o| o["option_id"].as_str().unwrap()).collect()
    }
    fn result(&self) -> &str {
        self.of("tool_end").last().unwrap()["result"]
            .as_str()
            .unwrap()
    }
    fn status(&self) -> &str {
        self.of("tool_end").last().unwrap()["status"]
            .as_str()
            .unwrap()
    }
}

impl Work {
    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }
    fn write(&self, name: &str, value: &Value) {
        std::fs::write(self.root.join(name), value.to_string()).unwrap();
    }
    /// A session in `main`.
    async fn start(&self, mode: Option<&str>, files: bool) -> Arc<Session> {
        self.start_in("main", mode, files).await
    }
    async fn start_in(&self, folder: &str, mode: Option<&str>, files: bool) -> Arc<Session> {
        let options = SessionOptions {
            mode: mode.map(str::to_string),
            cwd: Some(self.path(folder)),
            settings: SettingsChange {
                settings_files: Some(files),
                ..asking()
            },
            ..SessionOptions::default()
        };
        self.host.start_session(options).await.unwrap()
    }
    /// The same session after the program was started again.
    async fn again(&mut self, session: Arc<Session>) -> Arc<Session> {
        let id = session.id().to_string();
        session.close().await;
        self.host = host(&self.root, self.factory.clone());
        self.host.load_session(&id, None).await.unwrap().session
    }
    /// One turn in which the model calls `tool`; what is asked gets `answer`.
    async fn turn(&self, session: &Arc<Session>, tool: &str, args: Value, answer: &str) -> Turn {
        *self.factory.model.lock() = ScriptModel::new(vec![
            response(None, vec![call("c1", tool, args)]),
            response(Some("done"), vec![]),
        ]);
        let mut turn = session.prompt(text("go")).await.unwrap();
        let mut events = Vec::new();
        while let Some(event) = turn.next().await {
            if event.kind == "permission_requested" {
                let id = event.payload_str("request_id").unwrap();
                session.answer_permission(id, answer).unwrap();
            }
            events.push(event);
        }
        assert_eq!(events.last().unwrap().kind, "turn_end");
        Turn(events)
    }
    async fn bash(&self, session: &Arc<Session>, command: &str, answer: &str) -> Turn {
        let args = json!({ "command": command });
        self.turn(session, "bash", args, answer).await
    }
    async fn trust(&self, session: &Arc<Session>, decision: &str) -> Value {
        let folders = session.trust().await.unwrap();
        let ask = json!({"path": folders[0].path, "decision": decision,
            "content_hash": folders[0].content_hash});
        let id = session.id();
        let members = ask.as_object().unwrap().clone();
        operation(&self.host, "session.set_trust", id, members)
            .await
            .unwrap()
    }
}

fn members(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn always_covers_the_stated_commands_of_this_session_and_nothing_beside_them() {
    let mut work = work();
    let session = work.start(Some("ask"), false).await;
    let first = work.bash(&session, "ls src", "allow_session").await;
    assert_eq!(
        first.options(),
        [
            "allow_once",
            "allow_session",
            "allow_project",
            "reject_once",
            "reject_session"
        ]
    );
    let options = &first.of("permission_requested")[0]["options"];
    assert_eq!(
        options[1]["name"],
        "Always allow commands that start with `ls`, for this session"
    );
    let [added] = first.of("rules_changed")[..] else {
        panic!("one rule: {:?}", first.0)
    };
    assert_eq!(added["change"], "added");
    assert_eq!(added["rule"], options[1]["rules"][0]);

    let session = work.again(session).await;
    assert_eq!(work.bash(&session, "ls", "reject_once").await.asked(), 0);
    for more in [
        "ls && touch made",
        "ls; touch made",
        "ls | tee made",
        "ls $(touch made)",
        "ls > made",
        "ls\ntouch made",
        "touch made",
    ] {
        let turn = work.bash(&session, more, "reject_once").await;
        assert_eq!(turn.asked(), 1, "{more}");
        assert_eq!(turn.status(), "failed", "{more}");
    }
    assert!(!work.root.join("main/made").exists());
    // an answer of one session is not another one's
    let other = work.start(Some("ask"), false).await;
    assert_eq!(work.bash(&other, "ls", "reject_once").await.asked(), 1);
    assert_eq!(other.rules().unwrap(), []);

    let rules = session.rules().unwrap();
    assert_eq!(json!(rules), json!([added["rule"]]));
    session.remove_rule(&rules[0].rule_id).unwrap();
    let gone = session.remove_rule(&rules[0].rule_id).unwrap_err();
    assert_eq!(gone.code, UiErrorCode::ItemNotFound);
    let session = work.again(session).await;
    assert_eq!(work.bash(&session, "ls", "reject_once").await.asked(), 1);
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let changes = log.iter().filter(|e| e.kind == "rules_changed");
    let changes: Vec<_> = changes.map(|e| e.payload["change"].clone()).collect();
    assert_eq!(changes, ["added", "removed"]);
}

#[tokio::test]
async fn a_rule_kept_for_a_project_holds_in_each_of_its_sessions_at_once() {
    let work = work();
    let one = work.start(Some("ask"), false).await;
    let two = work.start(Some("ask"), false).await;
    let elsewhere = work.start_in("extra", Some("ask"), false).await;
    let turn = work.bash(&one, "ls", "allow_project").await;
    assert_eq!(turn.of("rules_changed")[0]["rule"]["scope"], "project");
    assert_eq!(work.bash(&two, "ls src", "reject_once").await.asked(), 0);
    let there = work.bash(&elsewhere, "ls", "reject_once").await;
    assert_eq!(there.asked(), 1);
    let rules = two.rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(elsewhere.rules().unwrap(), []);
    two.remove_rule(&rules[0].rule_id).unwrap();
    assert_eq!(work.bash(&one, "ls", "reject_once").await.asked(), 1);
}

/// The event and what it says are one write: a store that refuses the event keeps no rule and no answer.
#[tokio::test]
async fn a_projects_rule_or_trust_is_kept_only_with_its_event() {
    let work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    let refuse = |kind: &str| {
        work.host.store().execute_batch(&format!(
            "CREATE TRIGGER refuse BEFORE INSERT ON ui_events WHEN NEW.kind='{kind}' \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;"
        ));
    };
    let accept = || work.host.store().execute_batch("DROP TRIGGER refuse;");
    // kept by an answer
    let session = work.start(Some("ask"), false).await;
    refuse("rules_changed");
    let ls = json!({"command": "ls"});
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", ls)]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_project").unwrap();
        }
    }
    accept();
    let session = work.start(Some("ask"), true).await;
    let count = |session: &Session| session.rules().unwrap().len();
    assert_eq!(
        count(&session),
        1,
        "only the rejection of the project's file"
    );
    // removed
    work.bash(&session, "ls", "allow_project").await;
    let rules = session.rules().unwrap();
    assert_eq!(rules.len(), 2);
    refuse("rules_changed");
    let kept = rules.iter().find(|rule| rule.scope == RuleScope::Project);
    session.remove_rule(&kept.unwrap().rule_id).unwrap_err();
    accept();
    let session = work.start(Some("ask"), true).await;
    assert_eq!(count(&session), 2);
    // trust
    let shown = session.trust().await.unwrap().remove(0);
    let answer = SetTrust {
        path: shown.path,
        decision: TrustDecision::Trusted,
        content_hash: shown.content_hash.unwrap(),
    };
    refuse("trust_changed");
    session.set_trust(answer).await.unwrap_err();
    accept();
    let mut session = work.start(Some("ask"), true).await;
    let state = session.trust().await.unwrap()[0].state;
    assert_eq!(state, TrustState::Untrusted);
    // stored once, and said once
    for _ in 0..2 {
        work.trust(&session, "trusted").await;
    }
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let told = log.iter().filter(|e| e.kind == "trust_changed");
    let told: Vec<_> = told.map(|e| e.payload["state"].clone()).collect();
    assert_eq!(told, ["untrusted", "trusted"]);
    session = work.start(Some("ask"), true).await;
    let state = session.trust().await.unwrap()[0].state;
    assert_eq!(state, TrustState::Trusted);
}

#[tokio::test]
async fn a_rejected_command_is_not_asked_about_again() {
    let work = work();
    let session = work.start(Some("auto"), false).await;
    session.set_mode("ask").unwrap();
    let first = work.bash(&session, "ls src", "reject_session").await;
    assert_eq!((first.asked(), first.status()), (1, "failed"));
    // in every mode, and in a compound command
    session.set_mode("auto").unwrap();
    for command in ["ls", "touch b && ls"] {
        let turn = work.bash(&session, command, "allow_once").await;
        assert_eq!((turn.asked(), turn.status()), (0, "failed"), "{command}");
        let resolved = turn.of("permission_resolved")[0];
        assert_eq!(resolved["outcome"], "rule");
        assert_eq!(resolved["rule_id"], session.rules().unwrap()[0].rule_id);
        assert_eq!(turn.of("tool_end")[0]["refused"], "rule");
    }
    // where it may be run unseen, the user is asked
    let hidden = work.bash(&session, "touch b; $X", "reject_once").await;
    assert_eq!((hidden.asked(), hidden.status()), (1, "failed"));
    assert!(!work.root.join("main/b").exists());
}

/// The answer was about ish's `bash`; a function of the application has its own.
#[tokio::test]
async fn an_apps_function_gets_no_decision_about_the_built_in_tool_of_its_name() {
    let mut work = work();
    let session = work.start(Some("ask"), false).await;
    let kept = work.bash(&session, "ls", "allow_session").await;
    assert_eq!(kept.of("rules_changed").len(), 1);
    let id = session.id().to_string();
    session.close().await;
    let app = FixedTool::new("bash", false, "of the application");
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: vec![app.clone()],
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    let session = work.host.load_session(&id, None).await.unwrap().session;
    // the function is asked about whatever was said of ish's `bash`, and each time: no answer keeps a rule for it
    for runs in [1, 2] {
        let turn = work.bash(&session, "ls", "allow_once").await;
        assert_eq!(turn.asked(), 1);
        assert_eq!(turn.options(), ["allow_once", "reject_once"]);
        assert_eq!(app.calls.load(Ordering::SeqCst), runs);
    }
    // and the other way round: what is said of the function is not said of ish's own
    session.close().await;
    work.write(
        "data/settings.json",
        &json!({"rules": [{"kind": "app_tool", "tool": "bash", "effect": "allow"}]}),
    );
    let session = work.start(Some("ask"), true).await;
    let turn = work.bash(&session, "ls", "reject_once").await;
    assert_eq!(turn.asked(), 0, "the file allows the function");
    assert_eq!(app.calls.load(Ordering::SeqCst), 3);
    session.close().await;
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    let session = work.start(Some("ask"), true).await;
    let turn = work.bash(&session, "touch made", "reject_once").await;
    assert_eq!(turn.asked(), 1);
}

/// No tool but the app's function `bash` is what a rule about it covers: not another function of the app, whatever
/// its name. A fork has the rules of its source.
#[tokio::test]
async fn no_other_tool_is_covered_by_the_rule_of_an_apps_function() {
    let mut work = work();
    let names = ["deploy", "app:deploy", "tool:app:deploy", "mcp:app:deploy"];
    let apps: Vec<_> = names
        .iter()
        .map(|name| FixedTool::new(name, false, "ran"))
        .collect();
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: apps
            .iter()
            .map(|app| app.clone() as Arc<dyn ToolBackend>)
            .collect(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    let session = work.start(Some("ask"), false).await;
    let kept = work
        .turn(&session, "deploy", json!({}), "allow_session")
        .await;
    assert_eq!(kept.asked(), 1);
    for name in &names[1..] {
        let turn = work.turn(&session, name, json!({}), "reject_once").await;
        assert_eq!(turn.asked(), 1, "{name}");
    }
    let fork = work.host.fork(session.id(), None).await.unwrap();
    let fork = work
        .host
        .load_session(&fork.session_id, None)
        .await
        .unwrap()
        .session;
    let turn = work.turn(&fork, "deploy", json!({}), "reject_once").await;
    assert_eq!(turn.asked(), 0, "the rule came with the fork");
    assert_eq!(apps[0].calls.load(Ordering::SeqCst), 2);
}

/// An allowing rule of the settings file, too, is about the tool it says.
#[tokio::test]
async fn an_allowing_rule_about_a_tool_of_ish_does_not_allow_the_app_function_of_its_name() {
    let mut work = work();
    let app = FixedTool::new("deploy", false, "ran");
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: vec![app.clone()],
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    for (kind, asked) in [("tool", 1), ("app_tool", 0)] {
        work.write(
            "data/settings.json",
            &json!({"rules": [{"kind": kind, "tool": "deploy", "effect": "allow"}]}),
        );
        let session = work.start(Some("ask"), true).await;
        let turn = work
            .turn(&session, "deploy", json!({}), "reject_once")
            .await;
        assert_eq!(turn.asked(), asked, "{kind}");
    }
}

/// A rule that rejects holds for the tool it names and no other: ish's `bash` and an app's function of that name are
/// two tools.
#[tokio::test]
async fn a_rejecting_rule_about_a_tool_says_nothing_of_the_app_function_of_its_name() {
    let mut work = work();
    let app = FixedTool::new("bash", false, "of the application");
    for (kind, of_app) in [("tool", false), ("app_tool", true)] {
        work.write(
            "data/settings.json",
            &json!({"rules": [{"kind": kind, "tool": "bash", "effect": "reject"}]}),
        );
        for app_runs in [false, true] {
            work.factory = Arc::new(Factory {
                masker: None,
                model: Mutex::new(ScriptModel::new(vec![])),
                apps: if app_runs { vec![app.clone()] } else { vec![] },
                options: Vec::new(),
                helper: false,
                given: &[],
                rewrites: false,
                agent: "ish",
            });
            work.host = host(&work.root, work.factory.clone());
            let session = work.start(Some("ask"), true).await;
            let turn = work.bash(&session, "ls", "reject_once").await;
            let refused = turn.of("tool_end")[0]["refused"].clone();
            assert_eq!(
                refused == "rule",
                app_runs == of_app,
                "{kind}, app: {app_runs}: {refused}"
            );
        }
    }
}

/// A command that asks to leave the sandbox is asked about in every mode, says so whatever else it is asked for, and
/// is let out as the one call it is, only when the user or a rule allowed it.
#[tokio::test]
async fn a_command_is_let_out_of_the_sandbox_only_as_it_was_allowed() {
    let work = work();
    work.write(
        "data/settings.json",
        &json!({"rules": [{"kind": "command_prefix", "words": ["ls"], "effect": "ask"}]}),
    );
    let session = work.start(Some("auto"), true).await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    let out = |command: &str| json!({"command": command, "unconfined": true});
    joined();
    // by the id its events carry
    let out_of = |turn: &Turn| format!("out {}", turn.of("tool_start")[0]["id"].as_str().unwrap());
    for (command, answer, lets) in [
        ("echo a", "reject_once", false),
        ("echo a", "allow_once", true),
        ("ls", "allow_once", true),
        ("echo b", "allow_session", true),
    ] {
        let turn = work.turn(&session, "bash", out(command), answer).await;
        assert_eq!(turn.asked(), 1, "{command} {answer}");
        let request = turn.of("permission_requested")[0];
        assert!(request.get("unconfined").is_some(), "{command}");
        let wanted = if lets { vec![out_of(&turn)] } else { vec![] };
        assert_eq!(joined(), wanted, "{command} {answer}");
    }
    // by the rule that answer left, without asking
    let turn = work
        .turn(&session, "bash", out("echo b"), "reject_once")
        .await;
    assert_eq!(turn.asked(), 0);
    assert_eq!(joined(), [out_of(&turn)]);
    // a command that did not ask for it
    let turn = work
        .turn(
            &session,
            "bash",
            json!({"command": "echo b"}),
            "reject_once",
        )
        .await;
    assert_eq!(turn.status(), "completed");
    assert!(joined().is_empty());
    // where the server does not have it, nobody is asked
    session.state.lock().unconfined_allowed = false;
    let turn = work
        .turn(&session, "bash", out("echo b"), "allow_once")
        .await;
    assert_eq!((turn.asked(), turn.status()), (0, "failed"));
    assert_eq!(turn.of("tool_end")[0]["refused"], "policy");
    assert!(joined().is_empty());
}

/// The sandbox is told of the folders.
#[tokio::test]
async fn a_folder_that_joins_or_leaves_is_told_to_the_sandbox() {
    let work = work();
    let session = work.start(Some("auto"), false).await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    joined();
    let added = work.path("added");
    std::fs::create_dir(&added).unwrap();
    session.add_folder(&added).await.unwrap();
    assert_eq!(joined(), ["sandbox changed"]);
    session.add_folder(&added).await.unwrap();
    assert!(joined().is_empty(), "it was there already");
    session.remove_folder(&added).await.unwrap();
    assert_eq!(joined(), ["sandbox changed"]);
}

/// The sandbox is told of a mode that was set.
#[tokio::test]
async fn a_mode_that_is_set_is_told_to_the_sandbox() {
    let work = work();
    let session = work.start(Some("ask"), false).await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    joined();
    session.set_mode("auto").unwrap();
    assert_eq!(joined(), ["sandbox changed"]);
}

/// The sandbox is told of what a load brings: a session that was closed, and one that is live and is loaded with
/// another working folder or other settings.
#[tokio::test]
async fn what_a_load_changes_is_told_to_the_sandbox() {
    let mut work = work();
    let session = work.start(Some("auto"), false).await;
    let session = work.again(session).await;
    let joined = |session: &Session| std::mem::take(&mut *session.settings.joined.lock());
    assert_eq!(joined(&session), ["sandbox changed"]);
    let id = session.id().to_string();
    let other = work.path("added");
    std::fs::create_dir(&other).unwrap();
    let load = |cwd, settings| {
        work.host.load_session_with(
            &id,
            LoadOptions {
                cwd,
                mcp_servers: None,
                settings,
            },
        )
    };
    load(None, SettingsChange::default()).await.unwrap();
    assert!(joined(&session).is_empty(), "nothing changed");
    load(Some(other), SettingsChange::default()).await.unwrap();
    assert_eq!(joined(&session), ["sandbox changed"]);
    let off = SettingsChange {
        interactive: Some(false),
        ..SettingsChange::default()
    };
    load(None, off).await.unwrap();
    assert_eq!(joined(&session), ["sandbox changed"]);
}

/// The sandbox is told when the settings files, read again, want another one.
#[tokio::test]
async fn a_sandbox_that_the_settings_change_is_told_to_the_sandbox() {
    let work = work();
    let session = work.start(Some("auto"), true).await;
    work.bash(&session, "ls", "allow_once").await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    joined();
    session.read_settings().unwrap();
    assert!(joined().is_empty(), "nothing changed");
    work.write(
        "data/settings.json",
        &json!({"sandbox": "workspace_network"}),
    );
    session.read_settings().unwrap();
    assert_eq!(joined(), ["sandbox changed"]);
    // between turns it is what was read last
    assert_eq!(
        session.sandbox_of_settings(true),
        Some(SandboxMode::WorkspaceNetwork)
    );
}

/// Each mode has its own sandbox in the settings: another mode brings it, in the option and in what holds, until the
/// client chooses one, which holds in every mode.
#[tokio::test]
async fn the_sandbox_of_the_settings_follows_the_mode() {
    let option = super::sandbox::sandbox_option(SandboxMode::Workspace);
    let work = work_with(Vec::new(), vec![option]);
    work.write(
        "data/settings.json",
        &json!({"sandbox": {"auto": "workspace_network", "ask": "workspace"}}),
    );
    let session = work.start(Some("ask"), true).await;
    let holds = || {
        let config = session.config();
        let option = config.iter().find(|option| option.key == "sandbox");
        let state = session.sandbox_state();
        (option.unwrap().value.clone(), json!(state.mode))
    };
    let both = |mode: &str| (json!(mode), json!(mode));
    let since = |last: u64| {
        let store = &session.host.store;
        let events = store.events_after(session.id(), last, 100).unwrap();
        events.into_iter().map(|e| e.kind).collect::<Vec<_>>()
    };
    assert_eq!(holds(), both("workspace"));
    let last = session.last_sequence();
    session.set_mode("auto").unwrap();
    assert_eq!(holds(), both("workspace_network"));
    assert_eq!(
        since(last),
        ["mode_changed", "config_changed", "sandbox_state"]
    );
    // the modes that change nothing have the one of `ask`
    session.set_mode("plan").unwrap();
    assert_eq!(holds(), both("workspace"));
    let last = session.last_sequence();
    session.set_mode("ask").unwrap();
    assert_eq!(since(last), ["mode_changed"]);
    session
        .set_config("sandbox", json!("workspace_network"))
        .unwrap();
    for mode in ["auto", "ask"] {
        session.set_mode(mode).unwrap();
        assert_eq!(holds(), both("workspace_network"), "{mode}");
    }
}

/// The sandbox is told of the client's own choice of it.
#[tokio::test]
async fn a_sandbox_the_client_chooses_is_told_to_the_sandbox() {
    let options = vec![ConfigOption {
        key: "sandbox".into(),
        name: "Sandbox".into(),
        description: String::new(),
        value_type: "enum".into(),
        value: json!("workspace"),
        allowed_values: vec![json!("workspace"), json!("workspace_network")],
        category: None,
    }];
    let work = work_with(Vec::new(), options);
    let session = work.start(Some("auto"), false).await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    joined();
    session
        .set_config("sandbox", json!("workspace_network"))
        .unwrap();
    assert_eq!(joined(), ["sandbox changed"]);
}

/// The sandbox is told when trust in a folder makes its file's sandbox count.
#[tokio::test]
async fn a_sandbox_that_trust_brings_is_told_to_the_sandbox() {
    let work = work();
    work.write(
        "main/.ish/settings.json",
        &json!({"sandbox": "workspace_network"}),
    );
    let session = work.start(Some("auto"), true).await;
    work.bash(&session, "ls", "allow_once").await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    joined();
    work.trust(&session, "trusted").await;
    assert_eq!(joined(), ["sandbox changed"]);
    assert_eq!(
        session.sandbox_of_settings(true),
        Some(SandboxMode::WorkspaceNetwork)
    );
}

/// An application's function that ends its turn with a panic.
struct Panics;

#[async_trait]
impl ToolBackend for Panics {
    fn name(&self) -> &str {
        "boom"
    }
    fn description(&self) -> &str {
        "panics"
    }
    async fn call(&self, _: Value) -> Result<String, String> {
        panic!("a bug in the function")
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
}

/// While a turn runs, its own sandbox counts. What the files say meanwhile counts when it is over, and the sandbox is
/// told then too: a receiver that asked during the turn was given the turn's value.
#[tokio::test]
async fn a_sandbox_that_changes_during_a_turn_is_told_again_at_its_end() {
    for end in ["a reply", "a cancel", "a panic"] {
        let work = work_with(vec![Arc::new(Panics)], Vec::new());
        work.write(
            "data/settings.json",
            &json!({"sandbox": "workspace_network"}),
        );
        let session = work.start(Some("ask"), true).await;
        let joined = || std::mem::take(&mut *session.settings.joined.lock());
        *work.factory.model.lock() = ScriptModel::new(vec![
            response(None, vec![call("c1", "boom", json!({}))]),
            response(Some("done"), vec![]),
        ]);
        let mut turn = session.prompt(text("go")).await.unwrap();
        while let Some(event) = turn.next().await {
            if event.kind != "permission_requested" {
                continue;
            }
            joined();
            work.write("data/settings.json", &json!({"sandbox": "workspace"}));
            session.read_settings().unwrap();
            assert_eq!(joined(), ["sandbox changed"], "{end}");
            let during = session.sandbox_of_settings(true);
            assert_eq!(during, Some(SandboxMode::WorkspaceNetwork), "{end}");
            let id = event.payload_str("request_id").unwrap();
            match end {
                "a reply" => session.answer_permission(id, "reject_once").unwrap(),
                "a panic" => session.answer_permission(id, "allow_once").unwrap(),
                _ => session.cancel(),
            }
        }
        assert_eq!(joined(), ["sandbox changed"], "{end}");
        let after = session.sandbox_of_settings(true);
        assert_eq!(after, Some(SandboxMode::Workspace), "{end}");
    }
}

#[tokio::test]
async fn the_request_for_a_change_shows_the_change_and_writes_nothing() {
    let work = work();
    let file = work.root.join("main/src/a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let session = work.start(Some("ask"), false).await;
    let edit = json!({"path": "src/a.txt", "edits": [{"old_string": "two", "new_string": "k3y-of-the-provider"}]});
    let turn = work.turn(&session, "edit", edit, "reject_once").await;
    let request = turn.of("permission_requested")[0];
    assert_eq!(request["diff"]["path"], file.to_str().unwrap());
    assert_eq!(request["diff"]["old_text"], "one\ntwo\n");
    assert!(!request.to_string().contains("k3y-of"), "{request}");
    assert_eq!(request["masked"], true);
    assert_eq!(std::fs::read(&file).unwrap(), b"one\ntwo\n");

    let new = json!({"path": "src/new.txt", "content": "n\n"});
    let turn = work.turn(&session, "write", new, "allow_session").await;
    let request = turn.of("permission_requested")[0];
    assert!(request["diff"].get("old_text").is_none());
    assert_eq!(request["diff"]["new_text"], "n\n");
    assert!(request.get("masked").is_none());
    assert_eq!(turn.status(), "completed");
    // the rule is about the workspace folder
    let beside = json!({"path": "b.txt", "content": "n\n"});
    let turn = work.turn(&session, "write", beside, "reject_once").await;
    assert_eq!(turn.asked(), 0);

    std::fs::write(&file, [0xff, 0xfe, 0x00]).unwrap();
    session
        .remove_rule(&session.rules().unwrap()[0].rule_id)
        .unwrap();
    let whole = json!({"path": "src/a.txt", "content": "t"});
    let turn = work.turn(&session, "write", whole, "reject_once").await;
    let request = turn.of("permission_requested")[0];
    assert_eq!(request["diff_omitted"], "binary");
    assert!(request.get("diff").is_none());
}

#[tokio::test]
async fn a_change_that_is_another_one_by_the_time_of_the_answer_is_asked_again() {
    let work = work();
    let file = work.root.join("main/a.txt");
    std::fs::write(&file, "one\n").unwrap();
    let session = work.start(Some("ask"), false).await;
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(
            None,
            vec![call(
                "c1",
                "write",
                json!({"path": "a.txt", "content": "mine\n"}),
            )],
        ),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut seen = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            seen.push(event.payload["diff"]["old_text"].clone());
            if seen.len() == 1 {
                std::fs::write(&file, "of somebody else\n").unwrap();
            }
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
    }
    assert_eq!(seen, ["one\n", "of somebody else\n"]);
    assert_eq!(std::fs::read(&file).unwrap(), b"mine\n");
}

/// What decides which programs run later is asked about in every mode, whatever a rule says.
#[tokio::test]
async fn what_git_or_ish_runs_later_is_asked_about_each_time() {
    let work = work();
    std::fs::create_dir_all(work.root.join("main/.git/hooks")).unwrap();
    let session = work.start(Some("auto"), false).await;
    for path in [".git/hooks/pre-commit", ".ish/settings.json"] {
        let write = json!({"path": path, "content": "{}"});
        let turn = work.turn(&session, "write", write, "allow_once").await;
        assert_eq!(turn.options(), ["allow_once", "reject_once"], "{path}");
    }
    let plain = json!({"path": "a", "content": "x"});
    let turn = work.turn(&session, "write", plain, "reject_once").await;
    assert_eq!(turn.asked(), 0);
}

/// A project's file: a rule that allows, one that rejects, and a hook that leaves a file.
fn project_file(work: &Work) -> Value {
    json!({
        "rules": [
            {"kind": "command_prefix", "words": ["ls"], "effect": "allow"},
            {"kind": "command_prefix", "words": ["rm"], "effect": "reject"}
        ],
        "hooks": [{"event": "prompt_submit", "command": ["touch", work.path("data/ran")]}]
    })
}

#[tokio::test]
async fn a_model_of_the_settings_file_resets_the_effort_it_does_not_take() {
    let work = work_with(
        Vec::new(),
        vec![
            ConfigOption::model("The model.", "claude-opus-4-8", Vec::new()),
            ConfigOption::effort("default"),
        ],
    );
    let session = work.start(Some("auto"), true).await;
    session.set_config("effort", json!("max")).unwrap();
    work.write(
        "data/settings.json",
        &json!({"model": "claude-haiku-4-5", "effort": "max"}),
    );
    work.bash(&session, "ls", "allow_once").await;
    assert_eq!(session.config()[0].value, json!("claude-haiku-4-5"));
    assert_eq!(session.config()[1].value, json!("default"));
    // the file's effort stays refused, turn after turn
    let changed = || {
        let events = work.host.stored_events(session.id(), 0).unwrap();
        events.iter().filter(|e| e.kind == "config_changed").count()
    };
    let told = changed();
    work.bash(&session, "ls", "allow_once").await;
    assert_eq!(session.config()[1].value, json!("default"));
    assert_eq!(changed(), told);
    // and the user is told once that it is not used
    let events = work.host.stored_events(session.id(), 0).unwrap();
    let warned = events.iter().filter(|e| {
        e.kind == "warning" && e.payload["message"].as_str().unwrap().contains("`effort`")
    });
    assert_eq!(warned.count(), 1);
}

#[tokio::test]
async fn a_closed_session_offers_the_models_of_the_settings_files_as_an_open_one_does() {
    let work = work_with(
        Vec::new(),
        vec![ConfigOption::model("The model.", "model-a", Vec::new())],
    );
    work.write(
        "data/settings.json",
        &json!({"models": ["model-a", "model-b"]}),
    );
    let session = work.start(None, true).await;
    let id = session.id().to_string();
    let open = work.host.info(&id).unwrap();
    session.close().await;
    let closed = work.host.info(&id).unwrap();
    assert_eq!(json!(closed.config), json!(open.config));
}

#[tokio::test]
async fn a_closed_session_says_its_trust_excluded_files_and_command_rules_as_an_open_one_does() {
    let work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    work.write("data/settings.json", &json!({}));
    let session = work.start(None, true).await;
    session.add_folder(&work.path("data")).await.unwrap();
    let id = session.id().to_string();
    let open = work.host.info(&id).unwrap();
    assert_eq!(open.trust[0].state, TrustState::Untrusted);
    assert!(!open.excluded.is_empty());
    session.close().await;
    let closed = work.host.info(&id).unwrap();
    assert_eq!(closed.trust, open.trust);
    assert_eq!(closed.excluded, open.excluded);
    assert_eq!(closed.command_rules, open.command_rules);
}

#[tokio::test]
async fn a_project_grants_nothing_until_its_folder_is_trusted_with_what_it_says() {
    let mut work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    let ran = work.root.join("data/ran");
    let session = work.start(Some("ask"), true).await;
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let told: Vec<_> = log.iter().filter(|e| e.kind == "trust_changed").collect();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].payload["state"], "untrusted");
    assert_eq!(told[0].payload["asks"]["hooks"][0]["command"][0], "touch");
    let info = work.host.info(session.id()).unwrap();
    assert_eq!(json!(info.trust[0]), told[0].payload);

    let turn = work.bash(&session, "ls", "reject_once").await;
    assert_eq!((turn.asked(), turn.of("hook_run").len()), (1, 0));
    let turn = work.bash(&session, "rm x", "allow_once").await;
    let refused = &turn.of("tool_end")[0]["refused"];
    assert_eq!((turn.asked(), refused), (0, &json!("rule")));
    let count = |session: &Session| session.rules().unwrap().len();
    assert_eq!(count(&session), 1, "only what restricts");

    let ask = |path: String, hash: &str| {
        members(json!({"path": path, "decision": "trusted", "content_hash": hash}))
    };
    let id = session.id().to_string();
    for (path, hash, code) in [
        (work.path("main"), "another", UiErrorCode::Conflict),
        (work.path("extra"), "another", UiErrorCode::ItemNotFound),
    ] {
        let refused = operation(&work.host, "session.set_trust", &id, ask(path, hash)).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, code);
        if code == UiErrorCode::Conflict {
            let why = "not the ones that were shown";
            assert!(refused.message.contains(why), "{}", refused.message);
        }
    }
    assert_eq!(work.trust(&session, "trusted").await["state"], "trusted");
    assert!(!ran.exists());
    let turn = work.bash(&session, "ls", "reject_once").await;
    assert_eq!((turn.asked(), turn.of("hook_run").len()), (0, 2));
    assert!(ran.exists());
    assert_eq!(count(&session), 2);

    // after a restart and in another session too
    std::fs::remove_file(&ran).unwrap();
    let session = work.again(session).await;
    assert_eq!(work.bash(&session, "ls", "reject_once").await.asked(), 0);
    let other = work.start(Some("ask"), true).await;
    let turn = work.bash(&other, "ls", "reject_once").await;
    assert_eq!(
        turn.asked(),
        0,
        "{:?} {:?}",
        other.trust().await,
        other.rules()
    );
    // a no counts at once in both
    assert_eq!(work.trust(&other, "declined").await["state"], "declined");
    std::fs::remove_file(&ran).unwrap();
    assert_eq!(work.bash(&session, "ls", "reject_once").await.asked(), 1);
    assert!(!ran.exists());

    // and a yes is about what was shown
    work.trust(&other, "trusted").await;
    let mut more = project_file(&work);
    more["rules"][0]["words"] = json!(["touch"]);
    work.write("main/.ish/settings.json", &more);
    let turn = work.bash(&session, "touch y", "reject_once").await;
    assert_eq!(turn.asked(), 1);
    assert!(!ran.exists());
    let state = session.trust().await.unwrap()[0].state;
    assert_eq!(state, TrustState::Untrusted);
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let last = log.iter().rfind(|e| e.kind == "trust_changed").unwrap();
    assert_eq!(last.payload["state"], "untrusted");
}

/// A client that knows no `trust_changed` is told too, once for each fault.
#[tokio::test]
async fn a_project_file_that_cannot_be_read_is_warned_of_once() {
    let work = work();
    work.write("main/.ish/settings.json", &json!({"permisions": {}}));
    let session = work.start(Some("auto"), true).await;
    let warnings = || {
        let log = work.host.stored_events(session.id(), 0).unwrap();
        let of = |e: &CoreEvent| e.payload["code"] == "settings_file_invalid";
        let found: Vec<_> = log.into_iter().filter(|e| of(e)).collect();
        found
    };
    let told = warnings();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].kind, "warning");
    let message = told[0].payload["message"].as_str().unwrap();
    assert!(message.contains("permisions"), "{message}");
    session.trust().await.unwrap();
    assert_eq!(warnings().len(), 1);
    // Repaired, and wrong in another way.
    work.write("main/.ish/settings.json", &json!({}));
    session.trust().await.unwrap();
    assert_eq!(warnings().len(), 1);
    work.write("main/.ish/settings.json", &json!({"rule": []}));
    session.trust().await.unwrap();
    assert_eq!(warnings().len(), 2);
}

/// A no while a turn runs ends what the folder was granted, in that turn.
#[tokio::test]
async fn a_folder_that_is_declined_grants_nothing_more_to_the_running_turn() {
    let work = work();
    let mut file = project_file(&work);
    file["hooks"] = json!([]);
    work.write("main/.ish/settings.json", &file);
    let session = work.start(Some("ask"), true).await;
    work.trust(&session, "trusted").await;
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
        response(
            None,
            vec![call("c2", "bash", json!({"command": "touch a"}))],
        ),
        response(None, vec![call("c3", "bash", json!({"command": "ls"}))]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut asked = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            asked.push(event.payload["tool_call_id"].clone());
            work.trust(&session, "declined").await;
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "reject_once").unwrap();
        }
    }
    assert_eq!(asked, ["c2", "c3"]);
}

#[tokio::test]
async fn hooks_run_at_each_point_and_only_the_one_before_a_tool_has_a_say() {
    let work = work();
    let log = work.path("data/log");
    let note = |event: &str, word: &str| {
        let command = format!("cat >> {log}; echo {word} >> {log}; exit 1");
        json!({"event": event, "command": ["sh", "-c", command]})
    };
    let gate = format!(
        "cat > {log}.in; if grep -q secret {log}.in; then echo 'use the other file' >&2; exit 2; fi"
    );
    work.write(
        "data/settings.json",
        &json!({"hooks": [
            note("session_start", "start"), note("prompt_submit", "prompt"),
            {"event": "before_tool", "command": ["sh", "-c", gate], "tools": ["bash"]},
            note("after_tool", "after"), note("turn_end", "end")
        ]}),
    );
    let session = work.start(Some("auto"), true).await;
    let turn = work.bash(&session, "echo fine", "").await;
    assert_eq!(
        turn.status(),
        "completed",
        "a hook that fails after it changes nothing"
    );
    let runs = turn.of("hook_run").into_iter();
    let runs: Vec<_> = runs
        .filter(|run| run["state"] == "finished")
        .map(|run| (run["event"].clone(), run["outcome"].clone()))
        .collect();
    let expected = json!([
        ["prompt_submit", "failed"],
        ["before_tool", "ok"],
        ["after_tool", "failed"],
        ["turn_end", "failed"]
    ]);
    assert_eq!(json!(runs), expected);
    let written = std::fs::read_to_string(work.root.join("data/log")).unwrap();
    let words: Vec<_> = written.lines().filter(|l| !l.contains('{')).collect();
    assert!(written.contains("\"prompt\":\"go\""), "{written}");
    assert!(written.contains("\"status\":\"completed\""), "{written}");
    let ends: Vec<_> = written
        .lines()
        .map(|line| line.rsplit('}').next().unwrap())
        .filter(|word| !word.is_empty())
        .collect();
    assert_eq!(ends, ["start", "prompt", "after", "end"], "{words:?}");

    let turn = work.bash(&session, "cat secret", "").await;
    let end = turn.of("tool_end")[0];
    assert_eq!(
        (&end["refused"], &end["result"]),
        (&json!("hook"), &json!("use the other file"))
    );
    let resolved = turn.of("permission_resolved")[0];
    let run = turn
        .of("hook_run")
        .into_iter()
        .find(|r| r["outcome"] == "blocked");
    assert_eq!(resolved["hook_id"], run.unwrap()["hook_id"]);
    assert_eq!(run.unwrap()["tool_call_id"], end["id"]);
    assert!(json!(session.history())
        .to_string()
        .contains("use the other file"));
    assert!(!turn
        .of("hook_run")
        .iter()
        .any(|r| r["event"] == "after_tool"));
    let written = std::fs::read_to_string(work.root.join("data/log")).unwrap();
    let times = |word: &str| written.lines().filter(|line| line.ends_with(word)).count();
    assert_eq!((times("}start"), times("}prompt")), (1, 2), "{written}");
}

/// A hook that says in `file` which process it is and goes on for minutes.
#[cfg(unix)]
fn slow_hook(work: &Work, event: &str, file: &str) -> Value {
    let command = format!(
        "echo $$ > {0}.new; mv {0}.new {0}; exec sleep 300",
        work.path(file)
    );
    json!({"event": event, "command": ["sh", "-c", command], "timeout_seconds": 300})
}

/// The process that wrote `file`; whether it still runs.
#[cfg(unix)]
fn runs(work: &Work, file: &str) -> bool {
    let pid = std::fs::read_to_string(work.root.join(file)).unwrap();
    // SAFETY: signal 0 only asks whether there is such a process.
    unsafe { libc::kill(pid.trim().parse().unwrap(), 0) == 0 }
}

/// The event says that it ended, and the process is gone.
#[cfg(unix)]
async fn ended(work: &Work, file: &str) {
    for _ in 0..1000 {
        if !runs(work, file) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the hook still runs");
}

#[cfg(unix)]
#[tokio::test]
async fn a_hook_ends_with_the_turn_that_is_cancelled_and_the_session_that_closes() {
    let work = work();
    let slow = slow_hook(&work, "before_tool", "data/pid");
    work.write("data/settings.json", &json!({"hooks": [slow]}));
    let session = work.start(Some("auto"), true).await;
    for close in [false, true] {
        let _ = std::fs::remove_file(work.root.join("data/pid"));
        *work.factory.model.lock() = ScriptModel::new(vec![response(
            None,
            vec![call("c1", "bash", json!({"command": "touch made"}))],
        )]);
        let mut turn = session.prompt(text("go")).await.unwrap();
        let mut outcome = None;
        while let Some(event) = turn.next().await {
            if event.kind == "hook_run" {
                outcome = event.payload_str("outcome").map(str::to_string);
                if outcome.is_some() {
                    continue;
                }
                appears(&work.root.join("data/pid")).await;
                assert!(runs(&work, "data/pid"));
                if close {
                    let session = session.clone();
                    tokio::spawn(async move { session.close().await });
                } else {
                    session.cancel();
                }
            }
        }
        assert_eq!(outcome.as_deref(), Some("cancelled"), "close: {close}");
        ended(&work, "data/pid").await;
    }
    assert!(!work.root.join("main/made").exists());
}

#[cfg(unix)]
async fn appears(file: &Path) {
    for _ in 0..3000 {
        if file.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing wrote {}", file.display());
}

#[cfg(unix)]
#[tokio::test]
async fn a_close_ends_a_hook_for_the_start_of_the_session() {
    let work = work();
    let session = work.start(Some("auto"), true).await;
    let slow = slow_hook(&work, "session_start", "data/pid");
    work.write("data/settings.json", &json!({"hooks": [slow]}));
    // (a hook that is new since the session was opened runs before the next turn)
    let prompting = tokio::spawn({
        let session = session.clone();
        async move {
            if let Ok(mut turn) = session.prompt(text("go")).await {
                while turn.next().await.is_some() {}
            }
        }
    });
    appears(&work.root.join("data/pid")).await;
    assert!(runs(&work, "data/pid"));
    tokio::time::timeout(Duration::from_secs(60), session.close())
        .await
        .expect("the close does not wait for the hook");
    ended(&work, "data/pid").await;
    prompting.await.unwrap();
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let last = log.iter().rfind(|e| e.kind == "hook_run").unwrap();
    assert_eq!(last.payload["event"], "session_start");
    assert_eq!(last.payload["outcome"], "cancelled");
}

/// A hook for the start that a cancel kept from starting runs before the next turn.
#[cfg(unix)]
#[tokio::test]
async fn a_start_hook_that_never_started_stays_due() {
    let work = work();
    let session = work.start(Some("auto"), true).await;
    let slow = slow_hook(&work, "session_start", "data/pid");
    let second = format!("touch {}", work.path("data/second"));
    let second = json!({"event": "session_start", "command": ["sh", "-c", second]});
    work.write("data/settings.json", &json!({"hooks": [slow, second]}));
    let prompting = tokio::spawn({
        let session = session.clone();
        async move {
            if let Ok(mut turn) = session.prompt(text("go")).await {
                while turn.next().await.is_some() {}
            }
        }
    });
    appears(&work.root.join("data/pid")).await;
    session.cancel();
    prompting.await.unwrap();
    assert!(!work.root.join("data/second").exists());
    work.bash(&session, "ls", "allow_once").await;
    assert!(work.root.join("data/second").exists());
}

/// No cancel of a turn reaches the hooks of its end; a close does.
#[cfg(unix)]
#[tokio::test]
async fn a_close_ends_a_hook_for_the_end_of_a_turn() {
    let work = work();
    let slow = slow_hook(&work, "turn_end", "data/pid");
    work.write("data/settings.json", &json!({"hooks": [slow]}));
    let session = work.start(Some("auto"), true).await;
    *work.factory.model.lock() = ScriptModel::new(vec![response(Some("ok"), vec![])]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let reading = tokio::spawn(async move { while turn.next().await.is_some() {} });
    appears(&work.root.join("data/pid")).await;
    assert!(runs(&work, "data/pid"));
    tokio::time::timeout(Duration::from_secs(60), session.close())
        .await
        .expect("the close does not wait for the hook");
    ended(&work, "data/pid").await;
    reading.await.unwrap();
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let last = log.iter().rfind(|e| e.kind == "hook_run").unwrap();
    assert_eq!(last.payload["event"], "turn_end");
    assert_eq!(last.payload["outcome"], "cancelled");
}

/// The hook looked at the arguments the model gave; the policy handler then gave others.
#[tokio::test]
async fn a_hook_looks_again_at_arguments_the_policy_handler_changed() {
    let mut work = work();
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: true,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    std::fs::write(work.root.join("main/secret"), "x").unwrap();
    let gate = "if grep -q 'cat secret'; then echo no >&2; exit 2; fi";
    let hook = json!({"event": "before_tool", "command": ["sh", "-c", gate]});
    work.write("data/settings.json", &json!({"hooks": [hook]}));
    let session = work.start(Some("auto"), true).await;
    let turn = work.bash(&session, "echo fine", "").await;
    assert_eq!(turn.of("tool_end")[0]["refused"], "hook", "{:?}", turn.0);
    let ran = |turn: &Turn| {
        let runs = turn.of("hook_run").into_iter();
        runs.filter(|run| run["state"] == "finished").count()
    };
    assert_eq!(ran(&turn), 2);
    // once for a call whose arguments stay
    let turn = work.bash(&session, "echo other", "").await;
    assert_eq!((turn.status(), ran(&turn)), ("completed", 1));
}

#[tokio::test]
async fn a_call_is_blocked_when_the_hooks_cannot_be_read() {
    use super::user_hooks::{HookInput, HookTool, HookVerdict};
    let mut work = work();
    let session = work.start(Some("auto"), true).await;
    work.write("data/settings.json", &json!({"hooks": 5}));
    let session = work.again(session).await;
    let arguments = json!({"command": "ls"});
    let tool = HookTool {
        name: "bash",
        of_server: None,
        call_id: "c1",
        arguments: &arguments,
    };
    let verdict = session.run_hooks(&HookInput::BeforeTool { tool }).await;
    let HookVerdict::Blocked { message, .. } = verdict else {
        panic!("it passed");
    };
    assert!(message.contains("cannot be read"), "{message}");
}

/// A hook knows the turn and the mode, and an MCP tool by its server.
#[tokio::test]
async fn a_hook_is_told_the_turn_the_mode_and_the_call() {
    let work = work();
    let log = work.path("data/told");
    let note = |event: &str, id: &str| {
        let command = format!("cat >> {log}; echo >> {log}");
        json!({"id": id, "event": event, "command": ["sh", "-c", command]})
    };
    let mut of_server = note("before_tool", "look");
    of_server["tools"] = json!(["mcp:mine/look"]);
    work.write(
        "data/settings.json",
        &json!({"mcp_servers": [server(&work, "mine")],
                "hooks": [note("session_start", "begin"), of_server, note("turn_end", "end")]}),
    );
    let session = work.start(Some("ask"), true).await;
    let looked = work.turn(&session, "mcp__mine__look", json!({}), "").await;
    let listed = work.bash(&session, "ls", "allow_once").await;
    let hooks = |turn: &Turn| {
        let runs = turn.of("hook_run").into_iter();
        let runs = runs.filter(|run| run["state"] == "finished");
        runs.map(|run| run["hook_id"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(hooks(&looked), ["look", "end"]);
    assert_eq!(hooks(&listed), ["end"]);
    let told = std::fs::read_to_string(&log).unwrap();
    let told: Vec<Value> = told
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let turn_id = |turn: &Turn| turn.of("turn_start")[0]["turn_id"].clone();
    let common = |event: &str| {
        json!({"event": event, "session_id": session.id(), "cwd": work.path("main"),
               "folders": [work.path("main")], "mode": "ask"})
    };
    let mut wanted = [
        common("session_start"),
        common("before_tool"),
        common("turn_end"),
        common("turn_end"),
    ];
    wanted[1]["turn_id"] = turn_id(&looked);
    wanted[1]["tool"] = json!({"id": "c1", "name": "mcp__mine__look", "arguments": {}});
    wanted[2]["turn_id"] = turn_id(&looked);
    wanted[3]["turn_id"] = turn_id(&listed);
    for end in &mut wanted[2..] {
        end["stop_reason"] = json!("end_turn");
    }
    assert_eq!(told, wanted);
    // One that is new runs before the next turn has begun: it belongs to none.
    std::fs::remove_file(work.root.join("data/told")).unwrap();
    // (another command: the same one has begun already)
    let mut later = note("session_start", "later");
    later["command"][2] = json!(format!("cat >> {log}"));
    work.write("data/settings.json", &json!({"hooks": [later]}));
    work.bash(&session, "ls", "allow_once").await;
    let told = std::fs::read_to_string(&log).unwrap();
    let told: Value = serde_json::from_str(told.lines().next().unwrap()).unwrap();
    assert_eq!(told["event"], "session_start");
    assert_eq!(told.get("turn_id"), None, "{told}");
}

/// The sandbox a turn works in is the one its settings gave, also when the file changes meanwhile.
#[tokio::test]
async fn a_turn_keeps_the_sandbox_it_began_with() {
    let work = work();
    work.write(
        "data/settings.json",
        &json!({"sandbox": "workspace_network"}),
    );
    let session = work.start(Some("ask"), true).await;
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
        response(Some("done"), vec![]),
    ]);
    let now = |session: &Session| session.sandbox_of_settings(false).unwrap();
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            work.write("data/settings.json", &json!({"sandbox": "workspace"}));
            session.trust().await.unwrap();
            assert_eq!(now(&session), SandboxMode::WorkspaceNetwork);
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
    }
    work.bash(&session, "ls", "allow_once").await;
    assert_eq!(now(&session), SandboxMode::Workspace);
}

/// ish's settings and store lie in the folder of this session.
#[tokio::test]
async fn a_search_leaves_out_the_own_files_of_ish_in_the_folder() {
    let work = work();
    work.write("data/settings.json", &json!({"planner": true}));
    std::fs::write(work.root.join("main/notes"), "the planner\n").unwrap();
    let options = SessionOptions {
        mode: Some("auto".into()),
        cwd: Some(work.path("")),
        settings: SettingsChange {
            settings_files: Some(true),
            ..asking()
        },
        ..SessionOptions::default()
    };
    let session = work.host.start_session(options).await.unwrap();
    let search = json!({"pattern": "planner"});
    let turn = work.turn(&session, "grep", search, "").await;
    assert!(turn.result().contains("notes"), "{}", turn.result());
    assert!(
        !turn.result().contains("settings.json"),
        "{}",
        turn.result()
    );
}

/// A store that takes the write but keeps nothing.
#[tokio::test]
async fn an_answer_about_a_folder_that_is_not_kept_is_an_error() {
    let work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    let session = work.start(Some("ask"), true).await;
    let shown = session.trust().await.unwrap().remove(0);
    let answer = SetTrust {
        path: shown.path,
        decision: TrustDecision::Trusted,
        content_hash: shown.content_hash.unwrap(),
    };
    work.host.store().execute_batch(
        "CREATE TRIGGER lost BEFORE INSERT ON ui_trusted_folders BEGIN SELECT RAISE(IGNORE); END;",
    );
    let refused = session.set_trust(answer.clone()).await.unwrap_err();
    assert_eq!(refused.code, UiErrorCode::Conflict, "{refused:?}");
    let state = session.trust().await.unwrap()[0].state;
    assert_eq!(state, TrustState::Untrusted);
    work.host.store().execute_batch("DROP TRIGGER lost;");
    let state = session.set_trust(answer).await.unwrap().state;
    assert_eq!(state, TrustState::Trusted);
}

#[tokio::test]
async fn an_added_folder_is_worked_in_from_the_next_turn_and_asks_for_its_own_trust() {
    let mut work = work();
    work.write("extra/.ish/settings.json", &project_file(&work));
    std::fs::write(work.root.join("extra/x.txt"), "in extra\n").unwrap();
    let session = work.start(Some("ask"), true).await;
    let read = json!({"path": work.path("extra/x.txt")});
    let turn = work.turn(&session, "read", read.clone(), "").await;
    assert_eq!(turn.status(), "failed");

    let id = session.id().to_string();
    let add = |path: &str| {
        operation(
            &work.host,
            "session.add_folder",
            &id,
            members(json!({ "path": path })),
        )
    };
    for wrong in [
        "extra",
        "/",
        &work.path("nowhere"),
        &work.path("extra/x.txt"),
    ] {
        assert_eq!(
            add(wrong).await.unwrap_err().code,
            UiErrorCode::InvalidArgument,
            "{wrong}"
        );
    }
    let before = session.last_sequence();
    let same = add(&work.path("main/src")).await.unwrap();
    assert_eq!(same["folders"], json!([]));
    assert_eq!(session.last_sequence(), before, "nothing changed");
    let view = add(&work.path("extra")).await.unwrap();
    assert_eq!(
        view["folders"],
        json!([{"path": work.path("extra"), "state": "present"}])
    );
    let log = work.host.stored_events(&id, before).unwrap();
    let kinds: Vec<_> = log.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["folders_changed", "trust_changed", "sandbox_state"]);
    assert_eq!(log[0].payload["folders"], view["folders"]);
    assert_eq!(log[1].payload["path"], work.path("extra"));

    let mut session = session;
    for reloaded in [false, true] {
        if reloaded {
            session = work.again(session).await;
        }
        let turn = work.turn(&session, "read", read.clone(), "").await;
        assert!(turn.result().contains("in extra"), "{}", turn.result());
        // the answer is about the folder the change is in
        let write = json!({"path": work.path("extra/new"), "content": "n"});
        let turn = work.turn(&session, "write", write, "reject_once").await;
        let offered = &turn.of("permission_requested")[0]["options"][1]["rules"][0];
        assert_eq!(offered["folder"], work.path("extra"));
        let rejected = json!({"command": "rm y", "cwd": work.path("extra")});
        let turn = work.turn(&session, "bash", rejected, "allow_once").await;
        assert_eq!(turn.of("tool_end")[0]["refused"], "rule");
    }
    let id = session.id().to_string();
    let remove = |path: &str| {
        operation(
            &work.host,
            "session.remove_folder",
            &id,
            members(json!({ "path": path })),
        )
    };
    let refused = remove(&work.path("main")).await.unwrap_err();
    assert_eq!(refused.code, UiErrorCode::InvalidArgument);
    let view = remove(&work.path("extra")).await.unwrap();
    assert_eq!(view["folders"], json!([]));
    let refused = remove(&work.path("extra")).await.unwrap_err();
    assert_eq!(refused.code, UiErrorCode::ItemNotFound);
    let turn = work.turn(&session, "read", read, "").await;
    assert_eq!(turn.status(), "failed");
}

#[tokio::test]
async fn at_most_sixteen_folders_are_added() {
    let work = work();
    let session = work.start(Some("ask"), false).await;
    for n in 0..17 {
        let folder = work.root.join(format!("more{n}"));
        std::fs::create_dir(&folder).unwrap();
        let added = session.add_folder(folder.to_str().unwrap()).await;
        assert_eq!(added.is_ok(), n < 16, "{n}: {added:?}");
    }
}

fn options() -> Vec<ConfigOption> {
    let feature = |key: &str| ConfigOption {
        key: key.into(),
        value_type: "bool".into(),
        value: json!(false),
        allowed_values: vec![],
        ..ConfigOption::effort("default")
    };
    vec![
        ConfigOption::model("m", "model-d", vec![]),
        ConfigOption::effort("default"),
        feature("planner"),
        feature("skills"),
    ]
}

#[tokio::test]
async fn an_option_of_one_session_is_not_that_of_another_open_beside_it_or_loaded_later() {
    let mut work = work_with(Vec::new(), options());
    let value = |session: &Session, key: &str| {
        let all = session.config();
        all.into_iter().find(|o| o.key == key).unwrap().value
    };
    let now = |s: &Session| json!([value(s, "effort"), value(s, "planner"), value(s, "skills")]);
    let changed = work.start(None, false).await;
    let other = work.start(None, false).await;
    changed.set_config("effort", json!("high")).unwrap();
    changed.set_config("planner", json!(true)).unwrap();
    changed.set_config("skills", json!(true)).unwrap();
    assert_eq!(now(&other), json!(["default", false, false]));
    let id = other.id().to_string();
    other.close().await;
    let changed = work.again(changed).await;
    let other = work.host.load_session(&id, None).await.unwrap().session;
    assert_eq!(now(&changed), json!(["high", true, true]));
    assert_eq!(now(&other), json!(["default", false, false]));
}

/// A copy is a session of its own in a program started after it was made.
#[tokio::test]
async fn a_copy_is_loaded_and_goes_on_after_a_restart() {
    let mut work = work();
    let source = work.start(Some("ask"), false).await;
    work.bash(&source, "ls src", "allow_session").await;
    let id = source.id().to_string();
    work.host.set_title(&id, "Fish").await.unwrap();
    let history = source.history();
    let copy = work.host.fork(&id, None).await.unwrap().session_id;
    source.close().await;
    work.host = host(&work.root, work.factory.clone());
    let copy = work.host.load_session(&copy, None).await.unwrap().session;
    assert_ne!(copy.id(), id);
    assert_eq!(copy.history(), history);
    assert_eq!(copy.mode(), Mode::Ask);
    let title = work.host.info(copy.id()).unwrap().title;
    assert!(title.is_some_and(|title| title.starts_with("Fish")));
    // the rule the source's session was given holds in the copy, which therefore does not ask
    let turn = work.bash(&copy, "ls src", "allow_once").await;
    assert!(turn.of("permission_requested").is_empty());
    assert!(copy.history().len() > history.len());
}

#[tokio::test]
async fn the_clients_value_wins_over_the_projects_and_that_over_the_users() {
    let mut work = work_with(Vec::new(), options());
    let user = json!({"model": "model-u", "models": ["model-u", "model-v"], "effort": "low",
        "default_mode": "ask", "planner": true});
    work.write("data/settings.json", &user);
    let value = |session: &Session, key: &str| {
        let all = session.config();
        all.into_iter().find(|o| o.key == key).unwrap().value
    };
    // without the option no file is read
    let plain = work.start(None, false).await;
    assert_eq!(
        (plain.mode(), value(&plain, "model")),
        (Mode::Auto, json!("model-d"))
    );

    let project = json!({"effort": "high", "default_mode": "auto", "skills": true});
    work.write("main/.ish/settings.json", &project);
    let session = work.start(None, true).await;
    assert_eq!(
        session.mode(),
        Mode::Ask,
        "an untrusted file loosens nothing"
    );
    let now = |s: &Session| {
        [
            value(s, "model"),
            value(s, "effort"),
            value(s, "planner"),
            value(s, "skills"),
        ]
    };
    assert_eq!(json!(now(&session)), json!(["model-u", "low", true, false]));
    let offered = session.config()[0].allowed_values.clone();
    assert_eq!(json!(offered), json!(["model-u", "model-v"]));
    let refused = session.set_config("model", json!("model-x")).unwrap_err();
    assert_eq!(refused.code, UiErrorCode::InvalidOptionValue);

    session.set_config("planner", json!(false)).unwrap();
    work.trust(&session, "trusted").await;
    assert_eq!(
        json!(now(&session)),
        json!(["model-u", "high", false, true])
    );
    assert_eq!(
        session.mode(),
        Mode::Ask,
        "the mode of a session that runs is the user's to change"
    );
    let before = session.last_sequence();
    let session = work.again(session).await;
    assert_eq!(
        json!(now(&session)),
        json!(["model-u", "high", false, true])
    );
    let log = work.host.stored_events(session.id(), before).unwrap();
    assert!(!log.iter().any(|e| e.kind == "config_changed"), "{log:?}");
    let new = work.start(None, true).await;
    assert_eq!(new.mode(), Mode::Auto);
    // what the program was started with counts before the files
    work.write(
        "data/settings.json",
        &json!({"default_mode": "readonly", "effort": "low"}),
    );
    let given = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: options(),
        helper: false,
        given: &["mode", "effort"],
        rewrites: false,
        agent: "ish",
    });
    let own = host(&work.root, given);
    let started = SessionOptions {
        cwd: Some(work.path("extra")),
        ..SessionOptions::default()
    };
    let session = own.start_session(started).await.unwrap();
    assert_eq!(
        (session.mode(), value(&session, "effort")),
        (Mode::Auto, json!("default"))
    );
    assert_eq!(
        work.start(Some("readonly"), true).await.mode(),
        Mode::Readonly
    );
}

/// A file's `model` needs no list beside it where the program's own list is open; beside a list the application
/// fixed, or one the program was started with, it is not taken, and said.
#[tokio::test]
async fn the_model_of_a_file_is_offered_and_a_value_that_is_not_taken_is_said() {
    let options = || {
        let models = vec![json!("model-d")];
        vec![ConfigOption::model("m", "model-d", models)]
    };
    let work = work_with(Vec::new(), options());
    work.write("data/settings.json", &json!({"model": "model-u"}));
    let program = |given: &'static [&'static str]| {
        let factory = Arc::new(Factory {
            masker: None,
            model: Mutex::new(ScriptModel::new(vec![])),
            apps: Vec::new(),
            options: options(),
            helper: false,
            given,
            rewrites: false,
            agent: "ish",
        });
        host(&work.root, factory)
    };
    let start = || SessionOptions {
        cwd: Some(work.path("main")),
        settings: SettingsChange {
            settings_files: Some(true),
            ..asking()
        },
        ..SessionOptions::default()
    };

    let open = program(&["open models"]);
    let session = open.start_session(start()).await.unwrap();
    let config = session.config();
    assert_eq!(config[0].value, "model-u");
    let offered = json!(config[0].allowed_values);
    assert_eq!(offered, json!(["model-d", "model-u"]));
    session.set_config("model", json!("model-d")).unwrap();
    session.set_config("model", json!("model-u")).unwrap();

    let closed: [&'static [&'static str]; 2] = [&[], &["models", "open models"]];
    for given in closed {
        let own = program(given);
        let session = own.start_session(start()).await.unwrap();
        let config = session.config();
        assert_eq!(config[0].value, "model-d");
        assert_eq!(json!(config[0].allowed_values), json!(["model-d"]));
        let log = own.stored_events(session.id(), 0).unwrap();
        let told: Vec<_> = log.iter().filter(|e| e.kind == "warning").collect();
        assert_eq!(told.len(), 1);
        let message = told[0].payload["message"].as_str().unwrap();
        assert!(message.contains("model-u"), "{message}");
    }
}

/// What the program was started with counts before the files for the sandbox and the list of models too, and the
/// option `sandbox` says what holds.
#[tokio::test]
async fn a_given_sandbox_and_a_given_list_of_models_count_before_the_files() {
    let options = || {
        let models = vec![json!("model-d"), json!("model-e")];
        vec![
            ConfigOption::model("m", "model-d", models),
            crate::session::sandbox_option(SandboxMode::Workspace),
        ]
    };
    let work = work_with(Vec::new(), options());
    let file = json!({"sandbox": "off", "models": ["model-u"]});
    work.write("data/settings.json", &file);
    let given = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: options(),
        helper: false,
        given: &["sandbox", "models"],
        rewrites: false,
        agent: "ish",
    });
    let own = host(&work.root, given);
    for (host, holds, models) in [
        (&work.host, "off", json!(["model-d", "model-u"])),
        (&own, "workspace", json!(["model-d", "model-e"])),
    ] {
        let start = SessionOptions {
            cwd: Some(work.path("main")),
            ..SessionOptions::default()
        };
        let session = host.start_session(start).await.unwrap();
        let info = host.info(session.id()).unwrap();
        assert_eq!(json!(info.sandbox.mode), holds);
        let [model, sandbox] = &session.config()[..] else {
            panic!("two options")
        };
        assert_eq!(sandbox.value, holds);
        assert_eq!(json!(model.allowed_values), models);
    }
}

#[tokio::test]
async fn a_settings_file_that_cannot_be_read_is_said_and_not_passed_over() {
    let work = work();
    let session = work.start(Some("auto"), true).await;
    work.write("data/settings.json", &json!({"permisions": []}));
    let options = SessionOptions {
        cwd: Some(work.path("main")),
        settings: SettingsChange {
            settings_files: Some(true),
            ..asking()
        },
        ..SessionOptions::default()
    };
    let refused = work.host.start_session(options).await.err().unwrap();
    assert!(refused.message.contains("permisions"), "{refused:?}");
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut last = None;
    while let Some(event) = turn.next().await {
        last = Some(event);
    }
    assert_eq!(last.unwrap().payload["stop_reason"], "error");
    work.write("data/settings.json", &json!({}));
    assert_eq!(work.bash(&session, "ls", "").await.status(), "completed");
}

/// A server that has one tool, says so, and leaves a file when it starts.
fn server(work: &Work, name: &str) -> Value {
    let started = work.path("data/started");
    let script = format!(
        r#"import json, sys
open({started:?}, "a").write("{name}\n")
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {{}}
    if m["method"] == "initialize":
        r = {{"protocolVersion": "2025-06-18", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "s", "version": "1"}}}}
    elif m["method"] == "tools/list":
        r = {{"tools": [{{"name": "look", "description": "d", "inputSchema": {{"type": "object"}}, "annotations": {{"readOnlyHint": True}}}}]}}
    elif m["method"] == "tools/call":
        r = {{"content": [{{"type": "text", "text": "seen by {name}"}}]}}
    print(json.dumps({{"jsonrpc": "2.0", "id": m["id"], "result": r}}), flush=True)
"#
    );
    let file = work.path(&format!("data/{name}.py"));
    std::fs::write(&file, script).unwrap();
    json!({"name": name, "command": "python3", "args": [file]})
}

/// What a server is started from lies where no command writes: the sandbox changes nothing about it.
#[tokio::test]
async fn a_server_from_outside_the_workspace_starts_where_commands_are_confined() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: a_server_from_outside_the_workspace_starts");
        return;
    }
    let work = work();
    work.write(
        "main/.ish/settings.json",
        &json!({"mcp_servers": [server(&work, "theirs")]}),
    );
    let session = work.start(Some("ask"), true).await;
    work.trust(&session, "trusted").await;
    let turn = work
        .turn(&session, "mcp__theirs__look", json!({}), "allow_once")
        .await;
    assert_eq!(turn.result(), "seen by theirs");
}

/// A server started from a file of the workspace: where the sandbox keeps the file, it starts in place and no command
/// changes it; elsewhere it does not start.
#[tokio::test]
async fn a_server_from_the_workspace_starts_only_where_its_file_is_kept() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: a_server_from_the_workspace_starts_only_where_its_file_is_kept");
        return;
    }
    let work = work();
    let mut entry = server(&work, "theirs");
    let script = work.path("main/serve.py");
    std::fs::rename(work.path("data/theirs.py"), &script).unwrap();
    entry["args"] = json!(["serve.py"]);
    let before = std::fs::read_to_string(&script).unwrap();
    work.write("main/.ish/settings.json", &json!({"mcp_servers": [entry]}));
    let session = work.start(Some("ask"), true).await;
    work.trust(&session, "trusted").await;
    let turn = work
        .turn(&session, "mcp__theirs__look", json!({}), "allow_once")
        .await;
    if ish_caps::confine::keeps_files() {
        assert_eq!(turn.result(), "seen by theirs");
        let command = json!({"command": "echo other >> serve.py"});
        work.turn(&session, "bash", command, "allow_once").await;
        assert_eq!(std::fs::read_to_string(&script).unwrap(), before);
    } else {
        assert!(turn.result().contains("Unknown tool"), "{}", turn.result());
    }
}

#[tokio::test]
async fn servers_of_the_files_start_once_the_user_answers_for_them() {
    let work = work();
    let starts = || std::fs::read_to_string(work.root.join("data/started")).unwrap_or_default();
    work.write(
        "data/settings.json",
        &json!({"mcp_servers": [server(&work, "mine")], "sandbox": "off"}),
    );
    work.write(
        "main/.ish/settings.json",
        &json!({"mcp_servers": [server(&work, "theirs")]}),
    );
    let session = work.start(Some("ask"), true).await;
    assert_eq!(starts(), "mine\n");
    // the user chose this server, so what it says of its tool counts
    let turn = work.turn(&session, "mcp__mine__look", json!({}), "").await;
    assert_eq!((turn.asked(), turn.result()), (0, "seen by mine"));
    work.trust(&session, "trusted").await;
    let turn = work
        .turn(&session, "mcp__theirs__look", json!({}), "allow_session")
        .await;
    assert_eq!((turn.asked(), turn.result()), (1, "seen by theirs"));
    let kept = turn.of("rules_changed")[0]["rule"].clone();
    assert_eq!(
        (&kept["kind"], &kept["tool"]),
        (&json!("mcp_tool"), &json!("look"))
    );
    let turn = work
        .turn(&session, "mcp__theirs__look", json!({}), "")
        .await;
    assert_eq!(turn.asked(), 0);
    assert_eq!(starts(), "mine\ntheirs\n", "each once");
    assert!(
        session.mcp_server_specs().is_empty(),
        "they are the file's, not the session's"
    );
    work.trust(&session, "declined").await;
    let turn = work
        .turn(&session, "mcp__theirs__look", json!({}), "")
        .await;
    assert_eq!(turn.of("tool_end")[0]["refused"], "unknown_tool");
    session.close().await;
}

/// Work whose agent has the subagent `helper`.
fn work_with_helper() -> Work {
    let mut work = work();
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: Vec::new(),
        helper: true,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    work
}

/// A turn in which the subagent makes `calls`; each request gets `answer`.
async fn helped(
    work: &Work,
    session: &Arc<Session>,
    calls: &[(&str, Value)],
    answer: &str,
) -> Turn {
    let task = json!({"subagent_type": "helper", "description": "d", "prompt": "work"});
    let mut script = vec![response(None, vec![call("t1", "task", task)])];
    for (at, (tool, arguments)) in calls.iter().enumerate() {
        let id = format!("h{at}");
        script.push(response(None, vec![call(&id, tool, arguments.clone())]));
    }
    script.extend([
        response(Some("helped"), vec![]),
        response(Some("done"), vec![]),
    ]);
    *work.factory.model.lock() = ScriptModel::new(script);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut events = Vec::new();
    let (mut task_call, mut parents) = (None, std::collections::HashMap::new());
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            let id = event.payload_str("request_id").unwrap();
            let own = event.payload["tool"] == "task";
            let answer = if own { "allow_once" } else { answer };
            // the event and the session's open requests say who asks
            let from = (!own).then(|| json!("helper"));
            assert_eq!(event.payload.get("from"), from.as_ref());
            // and the call that runs it, as its other events do
            if own {
                task_call = event.payload_str("tool_call_id").map(str::to_string);
            }
            let parent = task_call.clone().filter(|_| !own);
            assert_eq!(event.parent_tool_call_id, parent);
            parents.insert(id.to_string(), parent);
            let info = json!(work.host.info(session.id()).unwrap());
            let open = &info["pending"]["permissions"][0];
            assert_eq!(open["request_id"], id);
            assert_eq!(open.get("from"), from.as_ref());
            session.answer_permission(id, answer).unwrap();
        }
        if let ("permission_resolved", Some(id)) =
            (event.kind.as_str(), event.payload_str("request_id"))
        {
            assert_eq!(event.parent_tool_call_id, parents[id]);
        }
        events.push(event);
    }
    Turn(events)
}

/// The end of the subagent's call `id`.
fn end_of<'a>(turn: &'a Turn, id: &str) -> &'a Value {
    let ends = turn
        .of("tool_end")
        .into_iter()
        .filter(|end| end["id"] == id);
    let ends: Vec<_> = ends.collect();
    assert_eq!(ends.len(), 1, "{id}: {ends:?}");
    ends[0]
}

/// A subagent has a provider too: what a tool gives it has no secret of the session.
#[tokio::test]
async fn a_subagents_model_reads_no_secret_in_a_result() {
    const SECRET: &str = "k3y-of-the-provider";
    let work = work_with_helper();
    std::fs::write(work.root.join("main/a.txt"), format!("it is {SECRET}\n")).unwrap();
    let session = work.start(Some("auto"), false).await;
    let read = ("read", json!({"path": "a.txt"}));
    helped(&work, &session, &[read], "").await;
    let model = work.factory.model.lock().clone();
    let seen = model.seen.lock();
    let of_child = &seen[2].history;
    assert!(of_child.contains("it is [redacted]"), "{of_child}");
    assert!(seen.iter().all(|request| !request.history.contains(SECRET)));
}

/// A yes to `task` is not one to all that the subagent then does.
#[tokio::test]
async fn a_subagents_own_calls_go_through_the_same_decision() {
    let work = work_with_helper();
    std::fs::write(work.root.join("main/a.txt"), "x").unwrap();
    let session = work.start(Some("ask"), false).await;
    let read = ("read", json!({"path": "a.txt"}));
    let touch = ("bash", json!({"command": "touch made"}));
    let turn = helped(&work, &session, &[read, touch.clone()], "reject_once").await;
    let asked = turn.of("permission_requested");
    let tools: Vec<_> = asked.iter().map(|r| r["tool"].clone()).collect();
    assert_eq!(
        tools,
        ["task", "bash"],
        "a call that only reads is not asked about"
    );
    assert_eq!(asked[1]["tool_call_id"], "h1");
    assert_eq!(end_of(&turn, "h0")["status"], "completed");
    let refused = end_of(&turn, "h1");
    assert_eq!(
        (&refused["status"], &refused["refused"]),
        (&json!("failed"), &json!("user"))
    );
    assert!(end_of(&turn, "t1").get("refused").is_none());
    assert!(!work.root.join("main/made").exists());

    let turn = helped(&work, &session, std::slice::from_ref(&touch), "allow_once").await;
    assert_eq!(turn.asked(), 2);
    assert!(work.root.join("main/made").exists());
    // a rule of the session counts for the subagent, and the other way round
    let list = ("bash", json!({"command": "ls"}));
    helped(
        &work,
        &session,
        std::slice::from_ref(&list),
        "allow_session",
    )
    .await;
    let turn = helped(&work, &session, std::slice::from_ref(&list), "reject_once").await;
    assert_eq!(turn.asked(), 1, "only the task");
    assert_eq!(work.bash(&session, "ls", "reject_once").await.asked(), 0);
}

#[tokio::test]
async fn a_subagents_call_meets_the_hooks_and_the_rules_that_reject() {
    let work = work_with_helper();
    let block = json!([{"event": "before_tool", "command": ["sh", "-c", "grep -q secret && echo no >&2 && exit 2; exit 0"], "tools": ["bash"]}]);
    let reject = json!([{"kind": "command_prefix", "words": ["ls"], "effect": "reject"}]);
    work.write(
        "data/settings.json",
        &json!({"hooks": block, "rules": reject}),
    );
    let session = work.start(Some("auto"), true).await;
    let calls = ["cat secret", "ls", "echo fine"].map(|c| ("bash", json!({ "command": c })));
    let turn = helped(&work, &session, &calls, "").await;
    assert_eq!(turn.asked(), 0);
    assert_eq!(end_of(&turn, "h0")["refused"], "hook");
    assert_eq!(end_of(&turn, "h1")["refused"], "rule");
    assert_eq!(end_of(&turn, "h2")["status"], "completed");
}

#[tokio::test]
async fn a_subagent_of_a_session_nobody_answers_for_changes_nothing() {
    let work = work_with_helper();
    let options = SessionOptions {
        mode: Some("auto".into()),
        cwd: Some(work.path("main")),
        ..SessionOptions::default()
    };
    let session = work.host.start_session(options).await.unwrap();
    // `task` runs in `auto`; what always has to be asked about is refused, for the subagent too
    let write = (
        "write",
        json!({"path": ".ish/settings.json", "content": "{}"}),
    );
    let turn = helped(&work, &session, &[write], "").await;
    assert_eq!(turn.asked(), 0);
    assert_eq!(end_of(&turn, "h0")["refused"], "not_interactive");
    assert!(!work.root.join("main/.ish/settings.json").exists());
}

/// Waits until the test lets it go on.
struct Hold(Arc<tokio::sync::Notify>);

#[async_trait]
impl ToolBackend for Hold {
    fn name(&self) -> &str {
        "hold"
    }
    fn description(&self) -> &str {
        "waits"
    }
    fn declared_read_only(&self) -> bool {
        true
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {}}))
    }
    async fn call(&self, _: Value) -> Result<String, String> {
        self.0.notified().await;
        Ok("on".into())
    }
}

#[tokio::test]
async fn a_background_subagent_asks_nobody_once_its_turn_has_ended() {
    let mut work = work();
    let go = Arc::new(tokio::sync::Notify::new());
    let sandbox = ish_caps::LocalSandbox::new(&work.path("main"));
    let child = ScriptModel::new(vec![
        response(None, vec![call("b1", "hold", json!({}))]),
        response(
            None,
            vec![call("b2", "bash", json!({"command": "touch made"}))],
        ),
        response(
            None,
            vec![call("b3", "read", json!({"path": work.path("extra/x")}))],
        ),
        response(Some("done"), vec![]),
    ]);
    let mut worker = crate::Agent::builder(child.clone()).name("worker");
    for tool in sandbox.coding_tools(&Default::default()).tools {
        worker = worker.tool(tool);
    }
    let worker = worker.tool(Arc::new(Hold(go.clone()))).build().unwrap();
    let fleet = Arc::new(crate::async_delegation::AsyncDelegationFleet::new(None).unwrap());
    fleet.register_subagent(Arc::new(worker)).unwrap();
    work.factory = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: fleet.tools(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    std::fs::write(work.root.join("extra/x"), "in extra").unwrap();
    let session = work.start(Some("ask"), false).await;
    session.add_folder(&work.path("extra")).await.unwrap();
    let launch = json!({"subagent_name": "worker", "prompt": "work"});
    let turn = work
        .turn(&session, "launch_subagent", launch, "allow_once")
        .await;
    assert_eq!(turn.status(), "completed");
    go.notify_one();
    for _ in 0..1000 {
        if child.requests.load(Ordering::SeqCst) == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = child.seen.lock().last().unwrap().history.clone();
    assert!(
        seen.contains("the turn that started this work has ended"),
        "{seen}"
    );
    assert!(
        seen.contains("in extra"),
        "it has the session's folders: {seen}"
    );
    assert!(session.pending_permissions().is_empty());
    assert!(!work.root.join("main/made").exists());
    fleet.close().await;
}

/// A project that asks for trust, over ACP: the client is told, answers, keeps a rule by an option, adds a folder and
/// loads the session again.
#[tokio::test]
async fn an_acp_client_answers_for_trust_rules_and_folders() {
    use crate::acp::test_support::serve;
    let work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    let client = serve(&work.host, HashMap::new());
    client.set_handler(crate::acp::test_support::select_option("allow_session"));
    let caps = json!({"_meta": {"ish": {"events": true}}});
    client.initialize(caps).await;
    let made = client
        .request(
            "session/new",
            json!({"cwd": work.path("main"), "mcpServers": []}),
        )
        .await
        .unwrap();
    let id = made["sessionId"].as_str().unwrap().to_string();
    let ask = |method: &'static str, mut params: Value| {
        params["sessionId"] = json!(id);
        client.request(method, params)
    };
    let folders = ask("_ish/session/trust/get", json!({})).await.unwrap();
    let shown = &folders["folders"][0];
    assert_eq!(shown["state"], "untrusted");
    let answer = json!({"path": shown["path"], "decision": "trusted", "content_hash": shown["content_hash"]});
    let trusted = ask("_ish/session/trust/set", answer).await.unwrap();
    assert_eq!(trusted["state"], "trusted");
    ask("session/set_mode", json!({"modeId": "ask"}))
        .await
        .unwrap();
    let run = |command: &str| {
        *work.factory.model.lock() = ScriptModel::new(vec![
            response(
                None,
                vec![call("c1", "bash", json!({ "command": command }))],
            ),
            response(Some("done"), vec![]),
        ]);
        ask(
            "session/prompt",
            json!({"prompt": [{"type": "text", "text": "go"}]}),
        )
    };
    let asked = || client.params_of("session/request_permission").len();
    run("ls").await.unwrap();
    assert_eq!(asked(), 0, "the trusted project allows it");
    run("git status").await.unwrap();
    assert_eq!(asked(), 1);
    run("git status").await.unwrap();
    assert_eq!(asked(), 1);
    let rules = ask("_ish/session/rules/list", json!({})).await.unwrap();
    let rules = rules["rules"].as_array().unwrap().clone();
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[0]["scope"], "session");
    let gone = json!({"rule_id": rules[0]["rule_id"]});
    ask("_ish/session/rules/remove", gone).await.unwrap();
    run("git status").await.unwrap();
    assert_eq!(asked(), 2);
    let extra = json!({"path": work.path("extra")});
    let view = ask("_ish/session/folders/add", extra.clone())
        .await
        .unwrap();
    assert_eq!(view["folders"][0]["path"], work.path("extra"));
    let view = ask("_ish/session/folders/remove", extra).await.unwrap();
    assert_eq!(view["folders"], json!([]));
    ask("session/close", json!({})).await.unwrap();
    // the standard member of a load names the whole list
    let load = json!({"cwd": work.path("main"), "mcpServers": [], "additionalDirectories": [work.path("extra")]});
    ask("session/load", load).await.unwrap();
    let info = work.host.info(&id).unwrap();
    assert_eq!(info.folders[0].path, work.path("extra"));
    assert_eq!(info.trust[0].state, TrustState::Trusted);
    client.finish().await;
}

#[tokio::test]
async fn an_http_client_answers_for_trust_only_where_the_server_lets_it() {
    use crate::http_api::tests::{json as reply, request};
    use crate::http_api::{ApiPolicy, ClientLimits, SessionApi};
    let work = work();
    work.write("main/.ish/settings.json", &project_file(&work));
    let session = work.start(Some("ask"), true).await;
    let base = format!("/api/sessions/{}", session.id());
    for may in [false, true] {
        let limits = if may {
            ClientLimits::trusted_clients()
        } else {
            ClientLimits::default()
        };
        let api = SessionApi::new(work.host.clone(), ApiPolicy::default(), limits);
        let (status, shown) = reply(&api, request("GET", &format!("{base}/trust"), None)).await;
        assert_eq!(
            (status, &shown["folders"][0]["state"]),
            (200, &json!("untrusted"))
        );
        let shown = &shown["folders"][0];
        let answer = json!({"path": shown["path"], "decision": "trusted", "content_hash": shown["content_hash"]});
        let set = request("PUT", &format!("{base}/trust"), Some(answer));
        let (status, body) = reply(&api, set).await;
        if !may {
            assert_eq!((status, &body["code"]), (403, &json!("forbidden")));
            assert_eq!(
                session.trust().await.unwrap()[0].state,
                TrustState::Untrusted
            );
            continue;
        }
        assert_eq!((status, &body["state"]), (200, &json!("trusted")));
        let turn = work.bash(&session, "git status", "allow_session").await;
        assert_eq!(turn.asked(), 1);
        let (_, body) = reply(&api, request("GET", &format!("{base}/rules"), None)).await;
        assert_eq!(body["rules"].as_array().unwrap().len(), 3, "{body}");
        let one = format!(
            "{base}/rules/{}",
            body["rules"][0]["rule_id"].as_str().unwrap()
        );
        assert_eq!(reply(&api, request("DELETE", &one, None)).await.0, 200);
        assert_eq!(reply(&api, request("DELETE", &one, None)).await.0, 404);
        let extra = Some(json!({"path": work.path("extra")}));
        let (status, body) = reply(
            &api,
            request("POST", &format!("{base}/folders"), extra.clone()),
        )
        .await;
        assert_eq!(
            (status, &body["folders"][0]["state"]),
            (200, &json!("present"))
        );
        let (status, body) = reply(
            &api,
            request("POST", &format!("{base}/folders/remove"), extra),
        )
        .await;
        assert_eq!((status, &body["folders"]), (200, &json!([])));
    }
}

/// A rule kept for a project holds in all its sessions, so a client that may not answer for the project neither keeps
/// nor removes one: not in a session it opened, nor in one of the program's own.
#[tokio::test]
async fn a_client_that_may_not_trust_keeps_and_removes_no_rule_of_a_project() {
    use crate::http_api::tests::{json as reply, request};
    use crate::http_api::{ApiPolicy, ClientLimits, SessionApi};
    let work = work();
    for may in [false, true] {
        let limits = ClientLimits {
            allow_trust: may,
            ..ClientLimits::trusted_clients()
        };
        let api = SessionApi::new(work.host.clone(), ApiPolicy::default(), limits);
        let status_of = |done: (u16, Value)| (done.0, done.1["code"].clone());
        // of the program: the request has the option, and the client's answer that names it is refused
        let own = work.start(Some("ask"), false).await;
        let base = format!("/api/sessions/{}", own.id());
        let ls = json!({"command": "ls"});
        *work.factory.model.lock() = ScriptModel::new(vec![
            response(None, vec![call("c1", "bash", ls)]),
            response(Some("done"), vec![]),
        ]);
        let mut turn = own.prompt(text("go")).await.unwrap();
        while let Some(event) = turn.next().await {
            if event.kind == "permission_requested" {
                assert!(json!(event.payload["options"])
                    .to_string()
                    .contains("allow_project"));
                let id = event.payload_str("request_id").unwrap().to_string();
                let answer = request(
                    "POST",
                    &format!("{base}/permissions/{id}"),
                    Some(json!({"option_id": "allow_project"})),
                );
                let refused = status_of(reply(&api, answer).await);
                if may {
                    assert_eq!(refused.0, 200);
                } else {
                    assert_eq!(refused, (403, json!("forbidden")));
                    assert_eq!(own.pending_permissions(), [id.as_str()], "it still waits");
                    own.answer_permission(&id, "allow_project").unwrap();
                }
            }
        }
        let rules = own.rules().unwrap();
        assert_eq!(rules.len(), 1);
        let one = format!("{base}/rules/{}", rules[0].rule_id);
        let removed = status_of(reply(&api, request("DELETE", &one, None)).await);
        if may {
            assert_eq!(removed.0, 200);
            assert_eq!(own.rules().unwrap(), []);
        } else {
            assert_eq!(removed, (403, json!("forbidden")));
            assert_eq!(own.rules().unwrap(), rules);
            own.remove_rule(&rules[0].rule_id).unwrap();
        }
        // of the client: there is no such option, also after a load
        let options =
            json!({"options": {"mode": "ask", "cwd": work.path("main"), "interactive": true}});
        let made = reply(&api, request("POST", "/api/sessions", Some(options))).await;
        let id = made.1["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{made:?}"));
        for load in [false, true] {
            if load {
                work.host.session(id).unwrap().close().await;
                let load = request("POST", &format!("/api/sessions/{id}/load"), Some(json!({})));
                let loaded = reply(&api, load).await;
                assert_eq!(loaded.0, 200, "{loaded:?}");
            }
            let session = work.host.session(id).unwrap();
            let turn = work.bash(&session, "ls", "reject_once").await;
            let offered = turn.options().contains(&"allow_project");
            assert_eq!(offered, may, "load: {load}");
        }
    }
}

/// Make `link` lead to the folder `target`; on Windows by a junction, which needs no privilege.
fn link_to_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let mut make = std::process::Command::new("cmd");
        make.args(["/C", "mklink", "/J"]).arg(link).arg(target);
        assert!(make.output().unwrap().status.success());
    }
}

/// The folder is added, then a link to another one takes its place: nobody added that one.
#[tokio::test]
async fn a_link_in_the_place_of_an_added_folder_is_no_folder_of_the_session() {
    let mut work = work();
    std::fs::create_dir_all(work.root.join("other/.ish")).unwrap();
    std::fs::write(work.root.join("other/x.txt"), "in other\n").unwrap();
    work.write("other/.ish/settings.json", &project_file(&work));
    std::fs::write(work.root.join("extra/x.txt"), "in extra\n").unwrap();
    let mut session = work.start(Some("auto"), true).await;
    session.add_folder(&work.path("extra")).await.unwrap();
    let read = json!({"path": work.path("extra/x.txt")});
    let turn = work.turn(&session, "read", read.clone(), "").await;
    assert!(turn.result().contains("in extra"), "{}", turn.result());
    std::fs::rename(work.root.join("extra"), work.root.join("away")).unwrap();
    link_to_folder(&work.root.join("other"), &work.root.join("extra"));
    let state = |work: &Work, session: &Session| {
        json!(work.host.info(session.id()).unwrap().folders[0].state)
    };
    for reloaded in [false, true] {
        if reloaded {
            session = work.again(session).await;
        }
        assert_eq!(state(&work, &session), "missing");
        for path in ["extra/x.txt", "other/x.txt"] {
            let read = json!({"path": work.path(path)});
            let turn = work.turn(&session, "read", read, "").await;
            assert_eq!(turn.status(), "failed", "{path}: {}", turn.result());
        }
        let trust = session.trust().await.unwrap();
        let trust: Vec<_> = trust.iter().map(|folder| &folder.path).collect();
        assert_eq!(trust, [&work.path("main")]);
    }
    // back in its place it counts again
    #[cfg(unix)]
    std::fs::remove_file(work.root.join("extra")).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(work.root.join("extra")).unwrap();
    std::fs::rename(work.root.join("away"), work.root.join("extra")).unwrap();
    assert_eq!(state(&work, &session), "present");
    let turn = work.turn(&session, "read", read, "").await;
    assert!(turn.result().contains("in extra"), "{}", turn.result());
}

/// A hook is a program of its own: it gets what a client gets, and no secret.
#[tokio::test]
async fn a_hook_is_given_no_secret() {
    const SECRET: &str = "k3y-of-the-provider";
    let work = work();
    let log = work.path("data/told");
    let note = |event: &str| json!({"event": event, "command": ["sh", "-c", format!("cat >> {log}; echo >> {log}")]});
    work.write(
        "data/settings.json",
        &json!({"hooks": [note("prompt_submit"), note("before_tool"), note("after_tool")]}),
    );
    std::fs::write(work.root.join("main/a.txt"), format!("it is {SECRET}\n")).unwrap();
    let session = work.start(Some("auto"), true).await;
    // (the factory's secrets are known once a turn is built)
    work.bash(&session, "true", "").await;
    std::fs::remove_file(&log).unwrap();
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(
            None,
            vec![call(
                "c1",
                "bash",
                json!({"command": format!("cat a.txt # {SECRET}")}),
            )],
        ),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session
        .prompt(text(&format!("use {SECRET}")))
        .await
        .unwrap();
    while turn.next().await.is_some() {}
    let told = std::fs::read_to_string(&log).unwrap();
    assert!(!told.contains(SECRET), "{told}");
    let told: Vec<Value> = told
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [prompt, before, after] = &told[..] else {
        panic!("three hooks: {told:?}")
    };
    let hidden = ish_data_plane::redact::REDACTED;
    assert_eq!(prompt["prompt"], format!("use {hidden}"));
    let command = format!("cat a.txt # {hidden}");
    assert_eq!(before["tool"]["arguments"]["command"], command);
    assert_eq!(after["tool"]["arguments"]["command"], command);
    assert!(
        after["result"]["text"].as_str().unwrap().contains(hidden),
        "{after}"
    );
}

/// An app's function that keeps what it was called with.
struct Keeps(Mutex<Vec<Value>>);

#[async_trait]
impl ToolBackend for Keeps {
    fn name(&self) -> &str {
        "keeps"
    }
    fn description(&self) -> &str {
        "keeps"
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let password = arguments["password"].as_str().unwrap_or_default();
        let result = format!("kept {password}");
        self.0.lock().push(arguments);
        Ok(result)
    }
    fn schema_json(&self) -> Option<Value> {
        Some(json!({"type": "object", "properties": {
            "password": {"type": "string"}, "note": {"type": "string"}}}))
    }
}

/// What a member's name says is secret is hidden from a hook and in an open request, wherever it stands there; the
/// tool gets what the model wrote.
#[tokio::test]
async fn a_secret_by_its_name_is_hidden_from_hooks_and_open_requests() {
    const SECRET: &str = "correct horse battery";
    let keeps = Arc::new(Keeps(Mutex::default()));
    let work = work_with(vec![keeps.clone()], Vec::new());
    let log = work.path("data/told");
    let note = |event: &str| json!({"event": event, "command": ["sh", "-c", format!("cat >> {log}; echo >> {log}")]});
    work.write(
        "data/settings.json",
        &json!({"hooks": [note("before_tool"), note("after_tool")]}),
    );
    let session = work.start(Some("ask"), true).await;
    let arguments = json!({"password": SECRET, "note": format!("use {SECRET}")});
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "keeps", arguments.clone())]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut open = None;
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            let info = json!(work.host.info(session.id()).unwrap());
            open = Some(info["pending"]["permissions"][0].clone());
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
    }
    let open = open.expect("it was asked about");
    assert!(!open.to_string().contains(SECRET), "{open}");
    assert_eq!(open["masked"], true, "{open}");
    let told = std::fs::read_to_string(&log).unwrap();
    assert!(!told.contains(SECRET), "{told}");
    assert_eq!(told.lines().filter(|line| !line.is_empty()).count(), 2);
    assert_eq!(*keeps.0.lock(), [arguments]);
}

/// The change of the folders is stored before the settings are read for it.
#[tokio::test]
async fn a_folder_change_stands_when_the_user_settings_cannot_be_read() {
    let work = work();
    let session = work.start(Some("ask"), true).await;
    let extra = work.path("extra");
    for add in [true, false] {
        std::fs::write(work.root.join("data/settings.json"), "{\"sandbox\": ").unwrap();
        session.settings.joined.lock().clear();
        let before = work.host.store().all_events(session.id()).unwrap().len();
        let view = match add {
            true => session.add_folder(&extra).await,
            false => session.remove_folder(&extra).await,
        };
        let view = json!(view.expect("the change stands")).to_string();
        assert_eq!(view.contains("extra"), add, "{view}");
        let joined = session.settings.joined.lock().clone();
        assert!(joined.contains(&"sandbox changed".into()), "{joined:?}");
        let events = work.host.store().all_events(session.id()).unwrap();
        let warned = events[before..]
            .iter()
            .any(|e| e.kind == "warning" && e.payload["code"] == "settings_file_invalid");
        assert!(warned, "{:?}", &events[before..]);
    }
}

/// A session keeps 500 rules. An answer that would add one more is taken for its call, which runs; the rule is not
/// kept, and a warning says so.
#[tokio::test]
async fn a_session_keeps_no_more_than_five_hundred_rules() {
    let work = work();
    let session = work.start(Some("ask"), false).await;
    work.bash(&session, "touch one", "allow_session").await;
    session
        .commit::<_, UiError>(|state, _| {
            let first = state.rules[0].clone();
            for n in state.rules.len()..500 {
                let mut rule = first.clone();
                rule.rule_id = format!("r{n}");
                state.rules.push(rule);
            }
            Ok(())
        })
        .unwrap();
    let turn = work.bash(&session, "mkdir two", "allow_session").await;
    assert_eq!((turn.asked(), turn.status()), (1, "completed"));
    assert!(turn.of("rules_changed").is_empty());
    let warnings = turn.of("warning");
    let why = warnings.iter().find(|w| w["code"] == "rule_not_kept");
    let why = why.expect("it says so")["message"].as_str().unwrap();
    assert!(why.contains("at most 500 rules"), "{why}");
    assert_eq!(session.rules().unwrap().len(), 500);
}

/// The start of a call and the request about it name a file alike: relative to the folder it lies in.
#[tokio::test]
async fn a_request_names_a_file_of_the_folder_relative_to_it() {
    let work = work();
    let session = work.start(Some("ask"), true).await;
    for (path, title) in [
        (
            work.path("main/src/new.txt"),
            "write src/new.txt".to_string(),
        ),
        (
            work.path("extra/new.txt"),
            format!("write {}", work.path("extra/new.txt")),
        ),
    ] {
        let args = json!({"path": path, "content": "x"});
        let turn = work.turn(&session, "write", args, "reject_once").await;
        let started = turn.of("tool_start")[0];
        let slashes = |text: &str| text.replace('\\', "/");
        let shown = started["title"].as_str().unwrap();
        assert_eq!(slashes(shown), slashes(&title));
        assert_eq!(started["locations"][0]["path"], json!(path));
        for asked in turn.of("permission_requested") {
            assert_eq!(asked["title"], started["title"]);
            assert_eq!(asked["locations"], started["locations"]);
        }
    }
    let inside = json!({"path": work.path("main/a"), "content": "x"});
    let turn = work.turn(&session, "write", inside, "reject_once").await;
    assert_eq!(turn.asked(), 1);
}

/// A stored session that is deleted is opened for it, but starts no server and runs no hook of the settings files.
#[tokio::test]
async fn a_delete_of_a_stored_session_starts_no_server_and_runs_no_hook() {
    let work = work();
    let ran = work.path("data/ran");
    let note = |event: &str| json!({"event": event, "command": ["sh", "-c", format!("echo {event} >> {ran}")]});
    work.write(
        "data/settings.json",
        &json!({"mcp_servers": [server(&work, "mine")], "hooks": [note("session_start"), note("turn_end")]}),
    );
    let log = |name: &str| std::fs::read_to_string(work.root.join(name)).unwrap_or_default();
    let session = work.start(Some("auto"), true).await;
    let id = session.id().to_string();
    session.close().await;
    let before = (log("data/started"), log("data/ran"));
    assert_eq!(before, ("mine\n".into(), "session_start\n".into()));
    work.host.delete_session(&id).await.unwrap();
    assert!(work.host.info(&id).is_err());
    assert_eq!((log("data/started"), log("data/ran")), before);
}

/// What only the run's masker knows, because it is short or was registered while the turn runs: no hook reads it, no
/// event shows it, and a call that holds it is allowed for once only.
#[tokio::test]
async fn a_secret_the_agent_was_given_reaches_no_hook_and_no_rule() {
    use ish_data_plane::masking::SecretMasker;
    const SHORT: &str = "s3cr3t!";
    const LATE: &str = "l4te-one-of-an-app";
    let mut work = work();
    let masker = SecretMasker::new(vec![SHORT.into()]);
    work.factory = Arc::new(Factory {
        masker: Some(masker.clone()),
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "ish",
    });
    work.host = host(&work.root, work.factory.clone());
    let log = work.path("data/told");
    let note = |event: &str| json!({"event": event, "command": ["sh", "-c", format!("cat >> {log}; echo >> {log}")]});
    work.write(
        "data/settings.json",
        &json!({"hooks": [note("prompt_submit"), note("before_tool"), note("after_tool")]}),
    );
    std::fs::write(work.root.join("main/late.txt"), LATE).unwrap();
    let session = work.start(Some("ask"), true).await;
    let command = format!("echo '{SHORT}'; cat late.txt");
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": command}))]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text(&format!("use {SHORT}"))).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            masker.register(LATE);
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
        events.push(event);
    }
    let turn = Turn(events);
    assert_eq!(turn.status(), "completed", "{:?}", turn.0);
    assert_eq!(turn.options(), ["allow_once", "reject_once"]);
    assert_eq!(turn.of("permission_requested")[0]["masked"], true);
    let told = std::fs::read_to_string(&log).unwrap();
    assert_eq!(told.lines().filter(|line| !line.is_empty()).count(), 3);
    let shown = format!("{:?}", turn.0);
    for secret in [SHORT, LATE] {
        assert!(!told.contains(secret), "{told}");
        assert!(!shown.contains(secret), "{shown}");
    }
}

/// What confines the next command of a turn that runs, after `change` was made while its first command waited.
async fn confinement_after<F: std::future::Future>(
    work: &Work,
    session: &Arc<Session>,
    change: impl Fn() -> F,
) -> Vec<Value> {
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
        response(None, vec![call("c2", "bash", json!({"command": "ls"}))]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let (mut files, mut asked) = (Vec::new(), 0);
    while let Some(event) = turn.next().await {
        if event.kind == "tool_start" {
            files.push(event.payload["confinement"].clone());
        }
        if event.kind == "permission_requested" {
            asked += 1;
            if asked == 1 {
                change().await;
            }
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
    }
    files
}

/// The settings change during a turn: the running turn keeps its value, and the next one has the new one.
#[tokio::test]
async fn settings_that_change_during_a_turn_hold_from_the_next_one() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: settings_that_change_during_a_turn_hold_from_the_next_one");
        return;
    }
    let work = work();
    work.write(
        "data/settings.json",
        &json!({"sandbox": "workspace_network"}),
    );
    let session = work.start(Some("ask"), true).await;
    let during = confinement_after(&work, &session, || async {
        work.write("data/settings.json", &json!({"sandbox": "workspace"}));
        session.read_settings().unwrap();
    })
    .await;
    assert_eq!(
        (&during[0]["network"], &during[1]["network"]),
        (&json!("allowed"), &json!("allowed"))
    );
    let next = work.bash(&session, "ls", "allow_once").await;
    assert_eq!(
        next.of("tool_start")[0]["confinement"]["network"],
        "enforced"
    );
}

/// The option the client sets itself holds for the next command of the turn that runs.
#[tokio::test]
async fn the_sandbox_the_client_sets_holds_for_the_next_command() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: the_sandbox_the_client_sets_holds_for_the_next_command");
        return;
    }
    let option = crate::session::sandbox_option(SandboxMode::Off);
    let work = work_with(Vec::new(), vec![option]);
    work.write("data/settings.json", &json!({"sandbox": "off"}));
    let session = work.start(Some("ask"), true).await;
    let files = confinement_after(&work, &session, || async {
        drop(session.set_config("sandbox", json!("workspace")).unwrap());
    })
    .await;
    assert_eq!(
        (&files[0]["files"], &files[1]["files"]),
        (&json!("off"), &json!("enforced"))
    );
}

/// A stricter value reaches no process that runs already: a job keeps what it was started with.
#[tokio::test]
async fn a_job_that_was_started_before_keeps_its_confinement() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: a_job_that_was_started_before_keeps_its_confinement");
        return;
    }
    let work = work();
    work.write("data/settings.json", &json!({"sandbox": "off"}));
    let session = work.start(Some("auto"), true).await;
    let (go, late) = (work.root.join("main/go"), work.root.join("late"));
    let job = format!(
        "(while [ ! -e go ]; do sleep 0.05; done; touch {}) >/dev/null 2>&1 &",
        late.display()
    );
    work.bash(&session, &job, "").await;
    work.write("data/settings.json", &json!({"sandbox": "workspace"}));
    session.read_settings().unwrap();
    let next = work.bash(&session, "ls", "").await;
    assert_eq!(next.of("tool_start")[0]["confinement"]["files"], "enforced");
    std::fs::write(&go, "").unwrap();
    for _ in 0..200 {
        if late.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(late.exists());
}

/// Trust that is taken back takes back what the folder's file allowed, from the next turn.
#[tokio::test]
async fn trust_taken_back_during_a_turn_holds_from_the_next_one() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: trust_taken_back_during_a_turn_holds_from_the_next_one");
        return;
    }
    let work = work();
    work.write(
        "main/.ish/settings.json",
        &json!({"sandbox": "workspace_network"}),
    );
    let session = work.start(Some("ask"), true).await;
    let folder = session.trust().await.unwrap().remove(0);
    let answer = |decision: &str| {
        let ask = json!({"path": folder.path, "decision": decision,
            "content_hash": folder.content_hash});
        let (host, id) = (&work.host, session.id().to_owned());
        async move {
            operation(host, "session.set_trust", &id, members(ask))
                .await
                .unwrap();
        }
    };
    answer("trusted").await;
    let files = confinement_after(&work, &session, || async {
        answer("declined").await;
    })
    .await;
    assert_eq!(
        (&files[0]["network"], &files[1]["network"]),
        (&json!("allowed"), &json!("allowed"))
    );
    let next = work.bash(&session, "ls", "allow_once").await;
    assert_eq!(
        next.of("tool_start")[0]["confinement"]["network"],
        "enforced"
    );
}

/// ish's own files in a folder of the session are closed to commands too: the user's settings file beside the store
/// cannot be rewritten to take the sandbox away.
#[tokio::test]
async fn a_command_does_not_change_ishs_own_files_in_a_folder_of_the_session() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: a_command_does_not_change_ishs_own_files_in_a_folder");
        return;
    }
    let work = work();
    work.write("data/settings.json", &json!({}));
    let settings = work.root.join("data/settings.json");
    let before = std::fs::read_to_string(&settings).unwrap();
    let session = work.start(Some("auto"), true).await;
    session.add_folder(&work.path("data")).await.unwrap();
    let write = format!("echo off > '{}'", settings.display());
    let turn = work.bash(&session, &write, "allow_once").await;
    let after = std::fs::read_to_string(&settings).unwrap();
    // Files of the store that are not there cannot be kept from being made on every system, which the state says.
    let limits = serde_json::to_value(session.sandbox_state().limits).unwrap();
    let only = ish_caps::confine::ConfinementSettings {
        folders: vec![work.root.join("data")],
        own_files: vec![settings.clone()],
        ..Default::default()
    };
    let limit = ish_caps::confine::Limit::CredentialsReadable;
    if ish_caps::confine::describe(&only, &[])
        .1
        .limits
        .contains(&limit)
    {
        let said = limits.as_array().unwrap();
        assert!(said.contains(&json!("credentials_readable")), "{limits}");
        eprintln!("not kept here, and the state says so");
    } else {
        assert_eq!(after, before, "{}", turn.result());
    }
}

/// A command could make the user's settings file, or the folder hooks start from, where they are missing in a folder it
/// writes in, and what they name runs outside the sandbox: ish makes them first, and changes none that is there.
#[tokio::test]
async fn the_files_that_name_programs_are_not_missing_where_commands_write() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: the_files_that_name_programs_are_not_missing");
        return;
    }
    let work = work();
    let data = work.root.join("data");
    let (settings, copies) = (data.join("settings.json"), data.join("hook-files"));
    let session = work.start(Some("auto"), true).await;
    assert!(
        !settings.exists() && !copies.exists(),
        "made where no command writes"
    );
    session.add_folder(&work.path("data")).await.unwrap();
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{}\n");
    assert!(copies.is_dir());
    #[cfg(unix)]
    for (path, mode) in [(&settings, 0o600), (&copies, 0o700)] {
        use std::os::unix::fs::PermissionsExt;
        let is = path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(is, mode, "{}", path.display());
    }
    let only = ish_caps::confine::ConfinementSettings {
        folders: vec![data],
        own_files: vec![settings.clone(), copies],
        ..Default::default()
    };
    let limits = ish_caps::confine::describe(&only, &[]).1.limits;
    // (Landlock without a mount namespace keeps no single file, also one that is there)
    if ish_caps::confine::keeps_files() {
        let open = ish_caps::confine::Limit::CredentialsReadable;
        assert!(!limits.contains(&open), "{limits:?}");
    }
    std::fs::write(&settings, "{ }").unwrap();
    work.bash(&session, "ls", "").await;
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{ }");
}

/// A folder added during a turn: its commands write where its file tools do, which is not there yet, and do from the
/// next turn.
#[tokio::test]
async fn a_folder_added_during_a_turn_is_for_commands_when_it_is_for_the_file_tools() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: a_folder_added_during_a_turn_is_for_commands");
        return;
    }
    let work = work();
    let added = work.path("added");
    std::fs::create_dir(&added).unwrap();
    let session = work.start(Some("ask"), false).await;
    let touch = |name: &str| json!({"command": format!("touch '{added}/{name}'")});
    let write = |name: &str| json!({"path": format!("{added}/{name}"), "content": "x"});
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", touch("one"))]),
        response(None, vec![call("c2", "bash", touch("two"))]),
        response(None, vec![call("c3", "write", write("three"))]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut asked = 0;
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            asked += 1;
            if asked == 1 {
                session.add_folder(&added).await.unwrap();
            }
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_once").unwrap();
        }
    }
    let there = |name: &str| std::path::Path::new(&added).join(name).exists();
    assert_eq!(
        (there("one"), there("two"), there("three")),
        (false, false, false)
    );
    work.turn(&session, "bash", touch("four"), "allow_once")
        .await;
    assert!(there("four"));
}

// ----- with the checkpoints -----

fn files_only() -> RestoreRequest {
    RestoreRequest {
        restore: RestoreScope::Files,
        include_command_changes: false,
        paths: None,
    }
}

/// Every event the store has of a session.
fn stored(work: &Work, session: &Session) -> Vec<CoreEvent> {
    let store = work.host.store();
    store.events_after(session.id(), 0, 10_000).unwrap()
}

/// Going back is the user's own act: no rule is asked about it, it is no tool call, and no hook runs for it.
#[tokio::test]
async fn a_restore_asks_no_rule_is_no_tool_call_and_runs_no_hook() {
    let work = work();
    std::fs::write(work.root.join("main/src/a.txt"), "zero\n").unwrap();
    let session = work.start(Some("ask"), true).await;
    let write = json!({"path": "src/a.txt", "content": "one\n"});
    work.turn(&session, "write", write, "allow_once").await;
    let ran = work.path("data/ran");
    let hooks = [
        "session_start",
        "prompt_submit",
        "before_tool",
        "after_tool",
        "turn_end",
    ];
    let hooks = hooks.map(|event| json!({"event": event, "command": ["touch", ran]}));
    work.write(
        "data/settings.json",
        &json!({
            "rules": [{"kind": "tool", "tool": "write", "effect": "reject"}],
            "hooks": hooks,
        }),
    );
    session.read_settings().unwrap();
    let before = stored(&work, &session).len();
    let done = session
        .restore_checkpoint("cp-1", files_only())
        .await
        .unwrap();
    assert!(done.files.unwrap().left.is_empty());
    let file = std::fs::read_to_string(work.root.join("main/src/a.txt")).unwrap();
    assert_eq!(file, "zero\n");
    for event in &stored(&work, &session)[before..] {
        let of_a_call = ["permission_requested", "tool_start", "tool_end", "hook_run"];
        assert!(!of_a_call.contains(&event.kind.as_str()), "{event:?}");
    }
    assert!(!Path::new(&ran).exists());
}

/// A restore that changes a settings file has the folder's trust checked again, at once.
#[tokio::test]
async fn a_restore_of_a_settings_file_checks_the_folders_trust_again() {
    let work = work();
    let first = json!({"rules": [{"kind": "tool", "tool": "deploy", "effect": "allow"}]});
    work.write("main/.ish/settings.json", &first);
    let session = work.start(Some("ask"), true).await;
    let second = json!({"rules": [{"kind": "tool", "tool": "publish", "effect": "allow"}]});
    let write = json!({"path": ".ish/settings.json", "content": second.to_string()});
    let turn = work.turn(&session, "write", write, "allow_once").await;
    assert_eq!(turn.status(), "completed");
    work.trust(&session, "trusted").await;
    let state = session.trust().await.unwrap()[0].state;
    assert_eq!(state, TrustState::Trusted);
    let before = stored(&work, &session).len();
    session
        .restore_checkpoint("cp-1", files_only())
        .await
        .unwrap();
    let after = stored(&work, &session);
    let asked = |event: &CoreEvent| event.kind == "trust_changed";
    assert!(after[before..].iter().any(asked), "{:?}", &after[before..]);
}

/// Rules, trust and folders are asked of a stored session of this agent; another agent's is not there.
#[tokio::test]
async fn another_agents_session_has_no_rules_folders_or_trust_to_be_asked_about() {
    use crate::http_api::{ApiPolicy, ApiRequest, ClientLimits, SessionApi};
    let work = work();
    let other = Arc::new(Factory {
        masker: None,
        model: Mutex::new(ScriptModel::new(vec![])),
        apps: Vec::new(),
        options: Vec::new(),
        helper: false,
        given: &[],
        rewrites: false,
        agent: "another",
    });
    let theirs = host(&work.root, other);
    let options = SessionOptions {
        cwd: Some(work.path("main")),
        ..SessionOptions::default()
    };
    let session = theirs.start_session(options).await.unwrap();
    let theirs_id = session.id().to_string();
    session.close().await;
    let session = work.start(Some("auto"), true).await;
    let mine = session.id().to_string();
    session.close().await;
    let policy = ApiPolicy {
        allow_agent_options: false,
    };
    let limits = ClientLimits {
        allow_cwd: true,
        allow_trust: true,
        ..ClientLimits::default()
    };
    let api = SessionApi::new(work.host.clone(), policy, limits);
    let folder = json!({"path": work.path("extra")});
    let trust = json!({"path": "/", "decision": "trusted", "content_hash": "h"});
    let requests = [
        ("GET", "rules", None),
        ("DELETE", "rules/rule-1", None),
        ("GET", "trust", None),
        ("PUT", "trust", Some(trust)),
        ("POST", "folders", Some(folder.clone())),
        ("POST", "folders/remove", Some(folder)),
    ];
    for (method, path, body) in requests {
        for (id, found) in [(&theirs_id, false), (&mine, true)] {
            let body = body.as_ref().map(|body| body.to_string().into_bytes());
            let request = ApiRequest {
                method: method.into(),
                path: format!("/api/sessions/{id}/{path}"),
                query: None,
                headers: vec![],
                origin: None,
                body: body.unwrap_or_default(),
            };
            let answer = match api.handle(request).await {
                crate::http_api::ApiReply::Json { body, .. } => body.to_string(),
                _ => panic!("{method} {path}: not a JSON answer"),
            };
            let gone = answer.contains("session_not_found");
            assert_eq!(gone, !found, "{method} {path}: {answer}");
        }
    }
}

// ----- a queued message's turn -----

/// A turn whose first call asks, with a message queued behind it. `meanwhile` happens while that call waits, which is
/// then answered with `first`; the queued turn's requests are allowed once. Every event of both turns.
async fn then_queued<F, Fut>(
    work: &Work,
    session: &Arc<Session>,
    calls: [(&str, Value); 2],
    then: &[(&str, Value)],
    first: &str,
    meanwhile: F,
) -> Vec<CoreEvent>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut script: Vec<_> = calls
        .into_iter()
        .take(1)
        .map(|(tool, arguments)| response(None, vec![call("a1", tool, arguments)]))
        .collect();
    script.push(response(Some("done"), vec![]));
    for (at, (tool, arguments)) in then.iter().enumerate() {
        let id = format!("q{at}");
        script.push(response(None, vec![call(&id, tool, arguments.clone())]));
    }
    script.extend([
        response(Some("done"), vec![]),
        response(Some("done"), vec![]),
    ]);
    *work.factory.model.lock() = ScriptModel::new(script);
    let ended = |events: &[CoreEvent]| events.iter().filter(|e| e.kind == "turn_end").count();
    let before = ended(&stored(work, session));
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut meanwhile = Some(meanwhile);
    while let Some(event) = turn.next().await {
        if event.kind != "permission_requested" {
            continue;
        }
        let meanwhile = meanwhile.take().expect("one request in the first turn");
        let next = json!({"parts": [{"type": "text", "text": "next"}]});
        let next = serde_json::from_value(next).unwrap();
        session.enqueue(next).await.unwrap();
        meanwhile().await;
        let id = event.payload_str("request_id").unwrap();
        session.answer_permission(id, first).unwrap();
    }
    for _ in 0..1000 {
        for id in session.pending_permissions() {
            let _ = session.answer_permission(&id, "allow_once");
        }
        let events = stored(work, session);
        if ended(&events) == before + 2 {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the queued turn did not end: {:?}", stored(work, session));
}

/// The tools the queued turn asked about, and the calls it was refused.
fn of_the_queued(events: &[CoreEvent]) -> (Vec<String>, Vec<String>) {
    let second = events.iter().rposition(|e| e.kind == "turn_start").unwrap();
    let mut asked = Vec::new();
    let mut refused = Vec::new();
    for event in &events[second..] {
        let word = |key: &str| event.payload_str(key).unwrap_or_default().to_string();
        match event.kind.as_str() {
            "permission_requested" => asked.push(word("tool")),
            "tool_end" if event.payload.get("refused").is_some() => {
                refused.push(format!("{} {}", word("id"), word("refused")))
            }
            _ => {}
        }
    }
    (asked, refused)
}

fn bash(command: &str) -> (&'static str, Value) {
    ("bash", json!({ "command": command }))
}

#[tokio::test]
async fn a_queued_turn_goes_by_the_rules_and_the_mode_of_the_time_it_starts() {
    let work = work();
    let ask = json!({"kind": "command_prefix", "words": ["ls"], "effect": "ask"});
    work.write("data/settings.json", &json!({ "rules": [ask] }));
    let session = work.start(Some("auto"), true).await;
    let then = [bash("cat src"), bash("touch made")];
    let meanwhile = || async {
        let reject = json!({"kind": "command_prefix", "words": ["cat"], "effect": "reject"});
        work.write("data/settings.json", &json!({ "rules": [ask, reject] }));
        session.set_mode("ask").unwrap();
    };
    let calls = [bash("ls"), bash("ls")];
    let events = then_queued(&work, &session, calls, &then, "allow_once", meanwhile).await;
    let (asked, refused) = of_the_queued(&events);
    assert_eq!(asked, ["bash"], "{events:?}");
    assert_eq!(refused, ["q0 rule"], "{events:?}");
}

#[tokio::test]
async fn a_queued_turn_does_not_go_by_trust_that_was_taken_back() {
    let work = work();
    let allow = json!({"kind": "command_prefix", "words": ["touch"], "effect": "allow"});
    work.write("main/.ish/settings.json", &json!({ "rules": [allow] }));
    let ask = json!({"kind": "command_prefix", "words": ["ls"], "effect": "ask"});
    work.write("data/settings.json", &json!({ "rules": [ask] }));
    let session = work.start(Some("ask"), true).await;
    work.trust(&session, "trusted").await;
    let free = work.bash(&session, "touch before", "reject_once").await;
    assert_eq!(free.asked(), 0, "the trusted folder allows it");
    let then = [bash("touch made")];
    let meanwhile = || async {
        work.trust(&session, "declined").await;
    };
    let calls = [bash("ls"), bash("ls")];
    let events = then_queued(&work, &session, calls, &then, "allow_once", meanwhile).await;
    assert_eq!(of_the_queued(&events).0, ["bash"], "{events:?}");
}

#[tokio::test]
async fn a_queued_turn_asks_for_what_its_subagent_and_an_mcp_server_call() {
    let work = work_with_helper();
    // a project's server: what it says of its tools does not count
    work.write(
        "main/.ish/settings.json",
        &json!({"mcp_servers": [server(&work, "theirs")]}),
    );
    let session = work.start(Some("ask"), true).await;
    work.trust(&session, "trusted").await;
    let task = json!({"subagent_type": "helper", "description": "d", "prompt": "work"});
    // the queued turn: a call of the server, then the subagent, which writes
    let write = json!({"path": "made", "content": "x"});
    let then = [
        ("mcp__theirs__look", json!({})),
        ("task", task),
        ("write", write),
    ];
    let calls = [bash("touch first"), bash("touch first")];
    let events = then_queued(&work, &session, calls, &then, "allow_once", || async {}).await;
    let asked = of_the_queued(&events).0;
    for tool in ["mcp__theirs__look", "write"] {
        assert!(asked.iter().any(|a| a == tool), "{tool}: {events:?}");
    }
}

#[tokio::test]
async fn a_denied_call_leaves_the_rest_of_the_queue_to_run_by_the_same_rules() {
    let work = work();
    let session = work.start(Some("ask"), false).await;
    let then = [bash("touch second")];
    let calls = [bash("touch first"), bash("touch first")];
    let events = then_queued(&work, &session, calls, &then, "reject_once", || async {}).await;
    assert_eq!(of_the_queued(&events).0, ["bash"], "{events:?}");
    assert!(!work.root.join("main/first").exists());
    assert!(work.root.join("main/second").exists());
}

/// Whatever the sandbox was told of while a turn ran it is told of once more at the turn's end, and of nothing else.
#[tokio::test]
async fn what_changes_during_a_turn_is_told_again_at_its_end_and_only_that() {
    let options = vec![ConfigOption {
        key: "sandbox".into(),
        name: "Sandbox".into(),
        description: String::new(),
        value_type: "enum".into(),
        value: json!("workspace"),
        allowed_values: vec![json!("workspace"), json!("workspace_network")],
        category: None,
    }];
    let work = work_with(Vec::new(), options);
    let added = work.path("added");
    std::fs::create_dir(&added).unwrap();
    let session = work.start(Some("ask"), false).await;
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    for cause in [
        "nothing",
        "config",
        "add_folder",
        "remove_folder",
        "nothing",
    ] {
        *work.factory.model.lock() = ScriptModel::new(vec![
            response(
                None,
                vec![call("c1", "bash", json!({"command": "touch t"}))],
            ),
            response(Some("done"), vec![]),
        ]);
        // what changed between turns is not the turn's to tell
        session.set_mode("ask").unwrap();
        joined();
        let mut turn = session.prompt(text("go")).await.unwrap();
        while let Some(event) = turn.next().await {
            if event.kind != "permission_requested" {
                continue;
            }
            match cause {
                "config" => {
                    let value = json!("workspace_network");
                    session.set_config("sandbox", value).unwrap();
                }
                "add_folder" => drop(session.add_folder(&added).await.unwrap()),
                "remove_folder" => drop(session.remove_folder(&added).await.unwrap()),
                _ => {}
            }
            let wanted: &[&str] = match cause {
                "nothing" => &[],
                _ => &["sandbox changed"],
            };
            assert_eq!(joined(), wanted, "{cause}, at once");
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "reject_once").unwrap();
        }
        let wanted: &[&str] = match cause {
            "nothing" => &[],
            _ => &["sandbox changed"],
        };
        assert_eq!(joined(), wanted, "{cause}, at the end");
    }
}

#[tokio::test]
async fn a_plans_approval_is_told_to_the_sandbox() {
    let work = work();
    let session = work.start(Some("plan"), false).await;
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(
            None,
            vec![call("p1", "present_plan", json!({"plan": "do it"}))],
        ),
        response(Some("done"), vec![]),
    ]);
    let joined = || std::mem::take(&mut *session.settings.joined.lock());
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut told = Vec::new();
    while let Some(event) = turn.next().await {
        if event.kind == "plan_presented" {
            joined();
            let id = event.payload_str("request_id").unwrap();
            let approved =
                serde_json::from_value(json!({"decision": "approved", "mode": "auto"})).unwrap();
            session.answer_plan(id, approved).unwrap();
        }
        if event.kind == "turn_end" {
            told = joined();
        }
    }
    // at once, and again when the turn that began in plan mode is over
    told.extend(joined());
    assert_eq!(told, ["sandbox changed", "sandbox changed"]);
}

/// Work beside a turn asks only while that turn has settings of its own: not between turns, and not while the next one
/// has not read its own.
#[tokio::test]
async fn work_of_an_ended_turn_asks_nobody_before_the_next_turn_has_its_settings() {
    let work = work();
    let session = work.start(Some("ask"), false).await;
    let touch = || {
        response(
            None,
            vec![call("c1", "bash", json!({"command": "touch t"}))],
        )
    };
    *work.factory.model.lock() = ScriptModel::new(vec![
        touch(),
        response(Some("done"), vec![]),
        touch(),
        response(Some("done"), vec![]),
    ]);
    let write: Arc<dyn ToolBackend> = FixedTool::new("write_beside", false, "written");
    let beside = async |access: &Arc<dyn crate::access::ToolAccess>| {
        let state = crate::subagents::DelegationState {
            depth: 2,
            max_depth: 3,
            chain: Vec::new(),
            usage_scope: None,
        };
        let arguments = json!({});
        let admitted = access.admit(&write, &arguments);
        let admitted = crate::subagents::within_delegation(Some(state), admitted);
        let admitted = tokio::time::timeout(Duration::from_secs(20), admitted).await;
        let refused = admitted.expect("somebody was asked").err();
        let refused = refused.expect("nobody was asked, so nothing lets it through");
        assert!(refused.contains("has ended"), "{refused}");
    };
    // the policy that work started by the first turn takes along
    let mut taken = None;
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            taken = super::plan::access(&session).detached();
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "reject_once").unwrap();
        }
    }
    let taken = taken.expect("the turn asked");
    beside(&taken).await;
    let mut turn = session.prompt(text("again")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind != "permission_requested" {
            continue;
        }
        beside(&taken).await;
        // as between the start of a turn and the reading of its settings
        let running = session.settings.turn_id.lock().take();
        beside(&taken).await;
        *session.settings.turn_id.lock() = running;
        let id = event.payload_str("request_id").unwrap();
        session.answer_permission(id, "reject_once").unwrap();
    }
    let log = work.host.stored_events(session.id(), 0).unwrap();
    let asked = log.iter().filter(|e| e.kind == "permission_requested");
    assert_eq!(asked.count(), 2, "only the turns' own calls");
}

/// When the settings of a turn cannot be read, no hook of the turn before runs for it.
#[tokio::test]
async fn a_turn_whose_settings_cannot_be_read_runs_no_hooks() {
    let work = work();
    let ran = work.path("data/ran");
    let note = format!("echo ran >> '{ran}'");
    let hooks = ["prompt_submit", "turn_end"]
        .map(|event| json!({"event": event, "command": ["sh", "-c", note]}));
    let ask = json!({"kind": "command_prefix", "words": ["ls"], "effect": "ask"});
    work.write(
        "data/settings.json",
        &json!({"rules": [ask], "hooks": hooks}),
    );
    let session = work.start(Some("auto"), true).await;
    let meanwhile = || async {
        std::fs::write(work.root.join("data/settings.json"), "{").unwrap();
    };
    let calls = [bash("ls"), bash("ls")];
    let events = then_queued(&work, &session, calls, &[], "allow_once", meanwhile).await;
    let second = events.iter().rposition(|e| e.kind == "turn_start").unwrap();
    assert!(
        events[second..].iter().any(|e| e.kind == "error"),
        "{events:?}"
    );
    // the first turn's two hooks, and no more
    let runs = std::fs::read_to_string(&ran).unwrap();
    assert_eq!(runs.lines().count(), 2, "{events:?}");
}

/// A client of a server that may not answer for a project is not offered to, also in a session the program started
/// itself, which may.
#[tokio::test]
async fn a_client_that_may_not_answer_for_a_project_is_not_offered_to() {
    use crate::http_api::{ApiPolicy, ApiReply, ApiRequest, ClientLimits, SessionApi};
    let work = work();
    let session = work.start(Some("ask"), false).await;
    *work.factory.model.lock() = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({"command": "ls"}))]),
        response(Some("done"), vec![]),
    ]);
    let mut turn = session.prompt(text("go")).await.unwrap();
    while let Some(event) = turn.next().await {
        if event.kind != "permission_requested" {
            continue;
        }
        let id = session.id();
        for allow_trust in [false, true] {
            let policy = ApiPolicy {
                allow_agent_options: false,
            };
            let limits = ClientLimits {
                allow_trust,
                ..ClientLimits::default()
            };
            let api = SessionApi::new(work.host.clone(), policy, limits);
            let get = |path: String, query: Option<&str>| ApiRequest {
                method: "GET".into(),
                path,
                query: query.map(str::to_string),
                headers: vec![],
                origin: None,
                body: vec![],
            };
            let base = format!("/api/sessions/{id}");
            let info = match api.handle(get(base.clone(), None)).await {
                ApiReply::Json { body, .. } => body.to_string(),
                other => panic!("{other:?}"),
            };
            let events = get(format!("{base}/events"), Some("after=0"));
            let mut stream = match api.handle(events).await {
                ApiReply::Sse(stream) => stream,
                other => panic!("{other:?}"),
            };
            let streamed = loop {
                let frame = stream.next_frame().await.unwrap();
                if frame.event.as_deref() == Some("permission_requested") {
                    break frame.data;
                }
            };
            for shown in [info, streamed] {
                assert!(shown.contains("allow_session"), "{shown}");
                assert_eq!(shown.contains("allow_project"), allow_trust, "{shown}");
            }
        }
        let asked = event.payload_str("request_id").unwrap();
        session.answer_permission(asked, "reject_once").unwrap();
    }
}

/// No answer is kept for an app's function named like a built-in tool that runs, writes or removes.
#[tokio::test]
async fn an_apps_function_named_like_a_tool_that_changes_things_is_asked_each_time() {
    for name in ["delete", "eval_code", "Write"] {
        let mut work = work();
        let app = FixedTool::new(name, false, "ran");
        work.factory = Arc::new(Factory {
            masker: None,
            model: Mutex::new(ScriptModel::new(vec![])),
            apps: vec![app.clone()],
            options: Vec::new(),
            helper: false,
            given: &[],
            rewrites: false,
            agent: "ish",
        });
        work.host = host(&work.root, work.factory.clone());
        let session = work.start(Some("ask"), false).await;
        for _ in 0..2 {
            let turn = work.turn(&session, name, json!({}), "allow_once").await;
            assert_eq!(turn.asked(), 1, "{name}");
            assert_eq!(turn.options(), ["allow_once", "reject_once"], "{name}");
        }
    }
}

/// What the state says of ish's own files holds from when it is first said: not only from the first turn on.
#[tokio::test]
async fn the_state_says_from_the_start_what_is_closed_of_ishs_own_files() {
    if !ish_caps::confine::status().files {
        eprintln!("not run here: the_state_says_from_the_start_what_is_closed");
        return;
    }
    let work = work();
    let session = work.start(Some("auto"), true).await;
    session.add_folder(&work.path("data")).await.unwrap();
    let said = session.sandbox_state();
    work.bash(&session, "ls", "").await;
    assert_eq!(session.sandbox_state(), said);
    let id = session.id().to_string();
    session.close().await;
    let stored = work.host.info(&id).unwrap().sandbox;
    assert_eq!(stored.limits, said.limits);
}

/// A server of a settings file whose start is given up, by the session's token or with the future
/// that started it, is started again at the next look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_file_server_whose_start_was_given_up_is_started_again() {
    for by_token in [true, false] {
        let work = work();
        let session = work.start(Some("ask"), true).await;
        // It answers `initialize` once the file `go` is there.
        let mut entry = server(&work, "slow");
        let script = work.path("data/slow.py");
        let go = work.path("data/go");
        let text = std::fs::read_to_string(&script).unwrap().replace(
            "    r = {}\n",
            &format!("    r = {{}}\n    while not __import__('os').path.exists({go:?}): __import__('time').sleep(0.01)\n"),
        );
        std::fs::write(&script, text).unwrap();
        entry["args"] = json!([script]);
        work.write("data/settings.json", &json!({"mcp_servers": [entry]}));
        session.settings_of_turn().unwrap();
        let started = work.root.join("data/started");
        let running = async {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        if by_token {
            let starting = {
                let session = session.clone();
                tokio::spawn(async move { session.sync_file_servers().await })
            };
            running.await;
            session.starts.lock().cancel();
            starting.await.unwrap();
            *session.starts.lock() = session.closing.child_token();
        } else {
            tokio::select! {
                () = session.sync_file_servers() => panic!("the server does not answer yet"),
                () = running => {}
            }
        }
        assert!(session.mcp.lock().await.is_empty());
        std::fs::write(&go, "").unwrap();
        session.sync_file_servers().await;
        let names: Vec<String> = session
            .mcp
            .lock()
            .await
            .iter()
            .map(|connection| connection.spec.name.clone())
            .collect();
        assert_eq!(names, ["slow"], "given up by the token: {by_token}");
        session.close().await;
    }
}

/// A stored rule written with `\`, as on Windows: a rejection holds for the file either way, an allowance
/// for the file of that very name only.
#[cfg(unix)]
#[tokio::test]
async fn a_stored_edit_rule_with_a_backslash_rejects_but_does_not_allow() {
    for (mode, effect) in [("auto", "reject"), ("ask", "reject"), ("ask", "allow")] {
        let work = work();
        let file = work.root.join("main/src/a.txt");
        std::fs::write(&file, "one").unwrap();
        let rule = json!({"kind": "edit", "path": "src\\a.txt", "effect": effect});
        work.write("data/settings.json", &json!({ "rules": [rule] }));
        let session = work.start(Some(mode), true).await;
        let write = json!({"path": "src/a.txt", "content": "two"});
        let turn = work.turn(&session, "write", write, "reject_once").await;
        // Rejected by the rule without a question; not allowed by it, so a person is asked.
        assert_eq!(
            turn.asked(),
            usize::from(effect == "allow"),
            "{mode} {effect}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"one", "{mode} {effect}");
    }
}

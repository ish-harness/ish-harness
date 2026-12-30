//! Two and three sessions of one host at work at once: what one is set to, does or records never
//! shows in another. Every turn calls `meet` first, which answers only once all of them are there,
//! so the turns do overlap.

use super::tests::{asking, call, response, text, ScriptModel};
use super::*;
use ish_data_plane::events::{CoreEvent, JobInfo, JobOutputRequest, RestoreRequest, RestoreScope};
use ish_data_plane::types::ModelResponse;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

const TIME: Duration = Duration::from_secs(30);

/// Answers once every other session's turn has called it too.
struct Meet(Arc<tokio::sync::Barrier>);

#[async_trait]
impl ToolBackend for Meet {
    fn name(&self) -> &str {
        "meet"
    }
    fn description(&self) -> &str {
        "waits for the other"
    }
    async fn call(&self, _: Value) -> Result<String, String> {
        tokio::time::timeout(TIME, self.0.wait())
            .await
            .map_err(|_| "the other turn never came")?;
        Ok("met".into())
    }
    fn read_only(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct Factory {
    models: parking_lot::Mutex<HashMap<String, Arc<ScriptModel>>>,
    /// Per turn built: the session and the model it is set to.
    built: parking_lot::Mutex<Vec<(String, String)>>,
    meet: Option<Arc<tokio::sync::Barrier>>,
}

impl SessionFactory for Factory {
    fn config_options(&self, _: &SessionContext) -> Vec<ConfigOption> {
        vec![ConfigOption::model("the model", "first", vec![])]
    }
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        let id = build.session_id.to_string();
        let model = build.config.get("model").and_then(Value::as_str);
        self.built
            .lock()
            .push((id.clone(), model.unwrap_or_default().to_string()));
        let sandbox = ish_caps::LocalSandbox::new(build.cwd.expect("a folder"));
        let mut tools = sandbox.coding_tools(&Default::default()).tools;
        tools.extend(
            self.meet
                .clone()
                .map(|meet| Arc::new(Meet(meet)) as Arc<dyn ToolBackend>),
        );
        Ok(TurnAgent {
            model: self.models.lock()[&id].clone(),
            tools,
            config: crate::RunnerConfig::default(),
            system_prompt: None,
            host: None,
        })
    }
}

/// One session, the folder it works in and the word only it uses.
struct One {
    session: Arc<Session>,
    folder: PathBuf,
}

type Two = Sessions<2>;

struct Sessions<const N: usize> {
    _dir: tempfile::TempDir,
    factory: Arc<Factory>,
    host: SessionHost,
    jobs: Arc<ProcessJobs>,
    one: [One; N],
}

impl<const N: usize> Sessions<N> {
    async fn new(mode: Option<&str>) -> Self {
        Self::with(mode, |_| Value::Null).await
    }

    /// `N` sessions, each in a folder of its own with the project settings `project` gives it.
    async fn with(mode: Option<&str>, project: impl Fn(&std::path::Path) -> Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let factory = Arc::new(Factory {
            meet: Some(Arc::new(tokio::sync::Barrier::new(N))),
            ..Factory::default()
        });
        let jobs = ProcessJobs::new();
        let host = SessionHost::new(SessionHostConfig {
            store: Arc::new(SessionStore::open(&root.join("sessions.db")).unwrap()),
            factory: factory.clone(),
            jobs: jobs.clone(),
        });
        let mut one = Vec::new();
        for name in &["a", "b", "c"][..N] {
            let folder = root.join(name);
            std::fs::create_dir_all(folder.join(".ish")).unwrap();
            let settings = project(&folder);
            let files = !settings.is_null();
            if files {
                std::fs::write(folder.join(".ish/settings.json"), settings.to_string()).unwrap();
            }
            let options = SessionOptions {
                mode: mode.map(str::to_string),
                cwd: Some(folder.to_string_lossy().into_owned()),
                settings: SettingsChange {
                    settings_files: Some(files),
                    ..asking()
                },
                ..SessionOptions::default()
            };
            let session = host.start_session(options).await.unwrap();
            one.push(One { session, folder });
        }
        Self {
            _dir: dir,
            factory,
            host,
            jobs,
            one: one.try_into().ok().unwrap(),
        }
    }

    /// Give each session its next turn's calls (each after `meet`), and run the turns at once.
    /// A permission one is asked for gets that session's answer.
    async fn turns(
        &self,
        calls: [Vec<(&str, Value)>; N],
        answers: [&str; N],
    ) -> [Vec<CoreEvent>; N] {
        for (one, calls) in self.one.iter().zip(calls) {
            let mut script: Vec<ModelResponse> =
                vec![response(None, vec![call("c0", "meet", json!({}))])];
            for (n, (tool, args)) in calls.into_iter().enumerate() {
                let id = format!("c{}", n + 1);
                script.push(response(None, vec![call(&id, tool, args)]));
            }
            script.push(response(Some("done"), vec![]));
            self.factory
                .models
                .lock()
                .insert(one.session.id().into(), ScriptModel::new(script));
        }
        let run = |one: &One, answer: &str| {
            let (session, answer) = (one.session.clone(), answer.to_string());
            async move {
                let mut turn = session.prompt(text("go")).await.unwrap();
                let mut events = Vec::new();
                while let Some(event) = turn.next().await {
                    if event.kind == "permission_requested" {
                        let id = event.payload_str("request_id").unwrap();
                        session.answer_permission(id, &answer).unwrap();
                    }
                    events.push(event);
                }
                events
            }
        };
        let all = self.one.iter().zip(answers);
        let all = futures::future::join_all(all.map(|(one, answer)| run(one, answer)));
        let events = tokio::time::timeout(TIME, all).await.expect("all end");
        events.try_into().expect("one list each")
    }

    fn log(&self, n: usize) -> Vec<CoreEvent> {
        let id = self.one[n].session.id();
        let log = self.host.stored_events(id, 0).unwrap();
        assert!(log.iter().all(|event| event.session_id == id));
        log
    }
}

fn of<'a>(events: &'a [CoreEvent], kind: &str) -> Vec<&'a Value> {
    let events = events.iter().filter(|event| event.kind == kind);
    events.map(|event| &event.payload).collect()
}

fn write(path: &str, content: &str) -> (&'static str, Value) {
    ("write", json!({"path": path, "content": content}))
}

#[cfg(unix)]
fn bash(command: &str) -> (&'static str, Value) {
    ("bash", json!({ "command": command }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_choice_is_the_one_sessions() {
    let two = Two::new(None).await;
    let [a, b] = [&two.one[0].session, &two.one[1].session];
    a.set_config("model", json!("second")).unwrap();
    two.turns([vec![], vec![]], ["", ""]).await;
    let built = two.factory.built.lock().clone();
    for (session, model) in [(a, "second"), (b, "first")] {
        let of_session: Vec<_> = built.iter().filter(|(id, _)| id == session.id()).collect();
        assert!(!of_session.is_empty());
        assert!(of_session.iter().all(|(_, m)| m == model), "{built:?}");
        let option = session.config().into_iter().find(|o| o.key == "model");
        assert_eq!(option.unwrap().value, model);
    }
    assert_eq!(of(&two.log(0), "config_changed").len(), 1);
    assert_eq!(of(&two.log(1), "config_changed").len(), 0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn live_output_goes_to_the_session_whose_command_printed_it() {
    let two = Two::new(None).await;
    // The same call ids in both.
    let print = |word: &str| bash(&format!("echo {word}; sleep 0.3; echo {word}; sleep 0.3"));
    let events = two
        .turns([vec![print("alpha")], vec![print("bravo")]], ["", ""])
        .await;
    for (n, (own, other)) in [("alpha", "bravo"), ("bravo", "alpha")].iter().enumerate() {
        let updates = of(&events[n], "tool_update");
        let shown: String = updates
            .iter()
            .map(|update| update["output"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(shown, format!("{own}\n{own}\n"));
        assert!(!json!(two.log(n)).to_string().contains(other));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jobs_events_and_output_are_its_sessions_alone() {
    let two = Two::new(None).await;
    for (n, (job, word)) in [("ja", "alpha"), ("jb", "bravo")].iter().enumerate() {
        let log = two.one[n].folder.join("job.log");
        std::fs::write(&log, format!("{word}\n")).unwrap();
        two.jobs.started(
            two.one[n].session.id(),
            JobInfo {
                job_id: job.to_string(),
                pid: i64::from(std::process::id()),
                command: format!("serve {word}"),
                started_at: 1,
                state: "running".into(),
                exit_code: None,
                tracking: None,
                log_path: Some(log.to_string_lossy().into_owned()),
            },
        );
    }
    two.turns([vec![], vec![]], ["", ""]).await;
    two.jobs.ended("ja", Some(0), None);
    let until = async {
        while of(&two.log(0), "background_job_ended").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(TIME, until).await.expect("its end");
    for (n, (own, other, word)) in [("ja", "jb", "alpha"), ("jb", "ja", "bravo")]
        .iter()
        .enumerate()
    {
        let session = &two.one[n].session;
        let listed: Vec<String> = session.jobs().into_iter().map(|job| job.job_id).collect();
        assert!(!listed.contains(&other.to_string()), "{listed:?}");
        let request = || JobOutputRequest {
            position: None,
            max_bytes: None,
        };
        let output = session.job_output(own, request()).await.unwrap();
        assert_eq!(output.text, format!("{word}\n"));
        let refused = session.job_output(other, request()).await.unwrap_err();
        assert_eq!(refused.code.as_str(), "job_not_found");
        assert!(!json!(two.log(n))
            .to_string()
            .contains(&format!("\"{other}\"")));
    }
    assert!(of(&two.log(1), "background_job_ended").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_mode_holds_back_only_the_session_that_is_in_it() {
    let two = Two::new(None).await;
    two.one[0].session.set_mode("plan").unwrap();
    let writes = [vec![write("f.txt", "a")], vec![write("f.txt", "b")]];
    let events = two.turns(writes, ["", ""]).await;
    assert!(!two.one[0].folder.join("f.txt").exists());
    assert_eq!(
        std::fs::read_to_string(two.one[1].folder.join("f.txt")).unwrap(),
        "b"
    );
    let status = |n: usize| of(&events[n], "tool_end").last().unwrap()["status"].clone();
    assert_ne!(status(0), "completed");
    assert_eq!(status(1), "completed");
    assert_eq!(two.one[1].session.mode(), Mode::Auto);
    assert!(of(&two.log(1), "mode_changed").is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folders_hooks_run_for_its_session_alone() {
    let two = Two::with(None, |folder| {
        let name = folder.file_name().unwrap().to_str().unwrap();
        // the hook says whose it is, in the folder it runs in
        let say = format!("echo {name} >> \"$PWD/ran\"");
        json!({"hooks": [{"event": "before_tool", "command": ["sh", "-c", say]}]})
    })
    .await;
    for one in &two.one {
        let folders = one.session.trust().await.unwrap();
        let ask = json!({"path": folders[0].path, "decision": "trusted",
            "content_hash": folders[0].content_hash});
        let members = ask.as_object().unwrap().clone();
        super::call::call(&two.host, "session.set_trust", one.session.id(), members)
            .await
            .unwrap();
    }
    two.turns([vec![], vec![]], ["", ""]).await;
    for (n, own) in ["a", "b"].iter().enumerate() {
        let ran = std::fs::read_to_string(two.one[n].folder.join("ran")).unwrap();
        assert_eq!(ran, format!("{own}\n"));
        // one call, one hook: it started and it finished
        let log = two.log(n);
        assert_eq!(of(&log, "hook_run").len(), 2, "{log:?}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_for_one_session_does_not_answer_for_the_other() {
    let two = Two::new(Some("ask")).await;
    let ls = || [vec![bash("ls")], vec![bash("ls")]];
    let first = two.turns(ls(), ["allow_session", "allow_once"]).await;
    let asked = |events: &[CoreEvent]| of(events, "permission_requested").len();
    assert_eq!([asked(&first[0]), asked(&first[1])], [1, 1]);
    let again = two.turns(ls(), ["allow_once", "allow_once"]).await;
    assert_eq!([asked(&again[0]), asked(&again[1])], [0, 1]);
    assert_eq!(two.one[0].session.rules().unwrap().len(), 1);
    assert!(two.one[1].session.rules().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn always_answers_in_three_sessions_of_different_modes_stay_in_their_own() {
    let three = Sessions::<3>::new(Some("ask")).await;
    let [a, b, c] = [0, 1, 2].map(|n| three.one[n].session.clone());
    b.set_mode("auto").unwrap();
    c.set_mode("plan").unwrap();
    let asked = |events: &[Vec<CoreEvent>; 3]| {
        [0, 1, 2].map(|n| of(&events[n], "permission_requested").len())
    };
    let status = |events: &[CoreEvent]| of(events, "tool_end").last().unwrap()["status"].clone();
    let ls = || [0, 1, 2].map(|_| vec![bash("ls")]);

    // One each in `ask`, `auto` and `plan`: only the first asks, and it is told "always".
    let calls = [
        vec![bash("ls")],
        vec![bash("ls")],
        vec![write("f.txt", "c")],
    ];
    let first = three
        .turns(calls, ["allow_session", "reject_once", "reject_once"])
        .await;
    assert_eq!(asked(&first), [1, 0, 0]);
    assert_eq!(status(&first[0]), "completed");
    assert_eq!(status(&first[1]), "completed");
    assert_ne!(status(&first[2]), "completed");
    assert!(!three.one[2].folder.join("f.txt").exists());
    assert_eq!(
        [a.mode(), b.mode(), c.mode()],
        [Mode::Ask, Mode::Auto, Mode::Plan]
    );

    // The other two ask too: the first one's "always allow" answers for neither.
    b.set_mode("ask").unwrap();
    c.set_mode("ask").unwrap();
    let second = three
        .turns(ls(), ["allow_once", "reject_session", "allow_once"])
        .await;
    assert_eq!(asked(&second), [0, 1, 1]);

    // And the second one's "always reject" answers for neither of the others.
    let third = three
        .turns(ls(), ["allow_once", "allow_once", "allow_once"])
        .await;
    assert_eq!(asked(&third), [0, 0, 1]);
    assert_eq!(status(&third[0]), "completed");
    assert_ne!(status(&third[1]), "completed");
    assert_eq!(status(&third[2]), "completed");
    let rules = [a, b, c].map(|session| session.rules().unwrap().len());
    assert_eq!(rules, [1, 1, 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_and_going_back_to_it_are_the_one_sessions() {
    let two = Two::new(None).await;
    let writes = [vec![write("f.txt", "a")], vec![write("f.txt", "b")]];
    two.turns(writes, ["", ""]).await;
    // Each counts its checkpoints from one, so the two have the same id: it names each one's own.
    let mut ids = Vec::new();
    for one in &two.one {
        let listed = one.session.checkpoints().await.unwrap().checkpoints;
        assert_eq!(listed.len(), 1);
        ids.push(listed[0].checkpoint_id.clone());
    }
    let back = || RestoreRequest {
        restore: RestoreScope::Both,
        include_command_changes: false,
        paths: None,
    };
    let [a, b] = [&two.one[0], &two.one[1]];
    a.session.restore_checkpoint(&ids[0], back()).await.unwrap();
    assert!(!a.folder.join("f.txt").exists());
    assert_eq!(
        std::fs::read_to_string(b.folder.join("f.txt")).unwrap(),
        "b"
    );
    assert!(a.session.history().is_empty());
    assert!(!b.session.history().is_empty());
    assert!(of(&two.log(1), "checkpoint_restored").is_empty());
    b.session.restore_checkpoint(&ids[1], back()).await.unwrap();
    assert!(!b.folder.join("f.txt").exists());
}

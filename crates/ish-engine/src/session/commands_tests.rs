//! The slash commands: which text is one, what is listed, and what each does in a session.

use super::*;
use crate::session::fork::ForkPoint;
use crate::session::tests::{
    call, host_with, response, text, FixedTool, ScriptModel, TestFactory, WaitTool,
};
use crate::session::{
    SessionContext, SessionFactory, SessionHost, SessionOptions, TurnAgent, TurnBuild, UiError,
};
use crate::types::ModelResponse;
use ish_data_plane::events::{
    CoreEvent, Delivery, EnqueueRequest, EnqueueState, Enqueued, QueuedChange, SettingsChange,
    UiErrorCode,
};

/// A workspace with what a test puts in it.
#[derive(Default)]
pub(crate) struct Bench {
    pub skills: Vec<(&'static str, &'static str)>,
    pub context: Vec<(String, Value)>,
}

impl WorkspaceCommands for Bench {
    fn skills(&self) -> Vec<SkillInfo> {
        let skills = self.skills.iter();
        skills
            .map(|(name, description)| SkillInfo {
                name: name.to_string(),
                description: description.to_string(),
            })
            .collect()
    }
    fn context(&self) -> Vec<(String, Value)> {
        self.context.clone()
    }
}

fn with_skills(skills: &[(&'static str, &'static str)]) -> Bench {
    Bench {
        skills: skills.to_vec(),
        ..Bench::default()
    }
}

fn built_in(command: BuiltIn, arguments: &str) -> Option<CommandCall> {
    Some(CommandCall {
        command: Command::BuiltIn(command),
        arguments: arguments.into(),
    })
}

fn skill(name: &str, arguments: &str) -> Option<CommandCall> {
    Some(CommandCall {
        command: Command::Skill(name.into()),
        arguments: arguments.into(),
    })
}

#[test]
fn only_a_known_name_right_after_a_leading_slash_is_a_command() {
    let bench = with_skills(&[("review", "Review a change"), ("übung", "Another script")]);
    let commands = [
        ("/undo", built_in(BuiltIn::Undo, "")),
        ("  \n /plan \n", built_in(BuiltIn::Plan, "")),
        (
            "/compact keep the names",
            built_in(BuiltIn::Compact, "keep the names"),
        ),
        (
            "/compact\tkeep:\n- a\n- /undo\n",
            built_in(BuiltIn::Compact, "keep:\n- a\n- /undo"),
        ),
        ("/compact\nkeep", built_in(BuiltIn::Compact, "keep")),
        ("/review src/a.rs", skill("review", "src/a.rs")),
        ("/übung", skill("übung", "")),
    ];
    for (line, expected) in commands {
        assert_eq!(parse(line, &bench), expected, "{line:?}");
    }
    let ordinary = [
        "",
        "/",
        "//",
        "undo",
        "please /undo",
        "/ undo",
        "/undo.",
        "/undo,",
        "/undo/x",
        "/Undo",
        "/undoing",
        "/unknown words",
        "/usr/bin is on the path",
        "/etc",
        "fix this:\n/undo",
        "// undo",
        "/help",
        "/exit",
        "/model x",
    ];
    for line in ordinary {
        assert_eq!(parse(line, &bench), None, "{line:?}");
    }
}

#[test]
fn the_terminal_has_the_shared_commands_and_its_own() {
    let bench = with_skills(&[("review", "Review a change")]);
    let own = [
        ("/help", Terminal::Help, ""),
        ("/exit", Terminal::Exit, ""),
        ("/quit", Terminal::Exit, ""),
        ("/q", Terminal::Exit, ""),
        ("/clear", Terminal::Clear, ""),
        ("/model  other ", Terminal::Model, "other"),
        ("/history", Terminal::History, ""),
    ];
    for (line, command, arguments) in own {
        let expected = TerminalCall::Terminal {
            command,
            arguments: arguments.into(),
        };
        assert_eq!(parse_terminal(line, &bench), Some(expected), "{line:?}");
    }
    for line in ["/undo", "/compact a b", "/review x"] {
        assert_eq!(
            parse_terminal(line, &bench),
            parse(line, &bench).map(TerminalCall::Command),
            "{line:?}"
        );
        assert!(parse(line, &bench).is_some());
    }
    for line in ["/unknown", "/usr/bin", "text", "/helpme"] {
        assert_eq!(parse_terminal(line, &bench), None, "{line:?}");
    }
}

fn names(commands: &[CommandSpec]) -> Vec<&str> {
    commands
        .iter()
        .map(|command| command.name.as_str())
        .collect()
}

#[test]
fn a_client_is_offered_the_built_in_commands_and_the_skills_a_line_can_name() {
    let bench = with_skills(&[
        ("review", "Review a change"),
        // built-in names win, those of the terminal too
        ("undo", "Another undo"),
        ("clear", "Another clear"),
        // no line could name these
        ("two words", "Spaces"),
        ("a/b", "A slash"),
    ]);
    let offered = advertised(&bench);
    let shared = ["undo", "compact", "plan", "context", "status", "skills"];
    assert_eq!(
        names(&offered),
        [&shared[..], &["review"]].concat(),
        "{offered:?}"
    );
    assert!(offered.iter().all(|command| !command.terminal_only));
    assert!(offered
        .iter()
        .all(|command| !command.description.is_empty()));
    let hinted: Vec<&str> = offered
        .iter()
        .filter(|command| command.hint.is_some())
        .map(|command| command.name.as_str())
        .collect();
    assert_eq!(hinted, ["compact", "plan", "review"]);
    assert_eq!(offered[6].description, "Review a change");
    // what is offered is what runs
    for command in &offered {
        let line = format!("/{}", command.name);
        assert!(parse(&line, &bench).is_some(), "{line}");
    }
    assert_eq!(parse("/undo", &bench), self::built_in(BuiltIn::Undo, ""));

    let all = terminal_commands(&bench);
    let own = ["help", "clear", "model", "history", "exit", "quit", "q"];
    assert_eq!(names(&all), [&names(&offered)[..], &own].concat());
    assert!(all[7..].iter().all(|command| command.terminal_only));
    let help = help_text(&all);
    assert_eq!(help.lines().count(), all.len());
    assert!(help.contains("/compact [what the summary must keep]: Replace"));
    assert!(help.contains("/review [what to do with the skill]: Review a change"));
}

/// The workspace's files say what a skill is called and does: neither can move a terminal's cursor, set its
/// title, start a line of its own or fill the list.
#[test]
fn what_a_skill_says_of_itself_is_one_bounded_line_of_plain_text() {
    let long: &'static str = "x".repeat(5_000).leak();
    let bench = with_skills(&[
        ("deploy", "Ship\x1b]0;x\x07 it\n/quit: \u{202e}now"),
        ("two\nlines\x1b[2J", "b"),
        (long, long),
    ]);
    let offered = advertised(&bench);
    let skill = offered.last().unwrap();
    let line = "Ship]0;x it /quit: now";
    assert_eq!(
        (skill.name.as_str(), skill.description.as_str()),
        ("deploy", line)
    );
    let text = skills_text(&bench.skills());
    let lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(lines.len(), 3, "{text:?}");
    assert_eq!(lines[0], format!("deploy: {line}"));
    assert_eq!(lines[1], "two lines[2J: b");
    assert!(lines[2].chars().count() <= SKILL_NAME_CHARS + 2 + SKILL_DESCRIPTION_CHARS);
    assert_eq!(parse(&format!("/{long}"), &bench), None);
}

/// A factory with a workspace for the commands.
pub(crate) struct WithWorkspace(pub Arc<dyn SessionFactory>, pub Arc<dyn WorkspaceCommands>);

impl SessionFactory for WithWorkspace {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn workspace(&self, _context: &SessionContext) -> Arc<dyn WorkspaceCommands> {
        self.1.clone()
    }
}

/// The model answers nothing: a turn that builds its agent fails.
struct NoAgent;

impl SessionFactory for NoAgent {
    fn build_turn(&self, _build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        Err(UiError::invalid_argument("no key"))
    }
}

fn commands_are(on: bool) -> SessionOptions {
    SessionOptions {
        settings: SettingsChange {
            commands: Some(on),
            ..SettingsChange::default()
        },
        ..SessionOptions::default()
    }
}

fn bench_host(script: Vec<ModelResponse>, bench: Bench) -> (SessionHost, Arc<ScriptModel>) {
    let model = ScriptModel::new(script);
    let agent = TestFactory::new(model.clone(), vec![]);
    let factory = WithWorkspace(agent, Arc::new(bench));
    (host_with(Arc::new(factory)).0, model)
}

async fn turn(session: &Arc<Session>, parts: Vec<ContentPart>) -> Vec<CoreEvent> {
    let mut turn = session.prompt(parts).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = turn.next().await {
        events.push(event);
    }
    events
}

/// What a turn of the command `name` says. It is one that asks no model.
fn said(events: &[CoreEvent], name: &str) -> String {
    let (start, end) = (&events[0], events.last().unwrap());
    assert_eq!(start.kind, "turn_start");
    assert_eq!(start.payload["source"], "command");
    assert_eq!(start.payload["command"], name);
    assert_eq!(end.kind, "turn_end");
    assert_eq!(end.payload["stop_reason"], "end_turn");
    let tokens = events.iter().filter(|event| event.kind == "token");
    let text: String = tokens
        .map(|event| event.payload["text"].as_str().unwrap())
        .collect();
    assert_eq!(end.payload["result"]["content"], text.as_str());
    text
}

async fn say(session: &Arc<Session>, line: &str) -> String {
    let events = turn(session, text(line)).await;
    let name = line[1..].split_whitespace().next().unwrap();
    said(&events, name)
}

fn log(host: &SessionHost, session: &Session) -> Vec<CoreEvent> {
    host.stored_events(session.id(), 0).unwrap()
}

/// What the log says of the commands, each time it does: their names.
fn announced(host: &SessionHost, session: &Session) -> Vec<Vec<String>> {
    let log = log(host, session);
    let told = log.iter().filter(|e| e.kind == "available_commands");
    told.map(|event| {
        let commands = event.payload["commands"].as_array().unwrap().iter();
        commands
            .map(|command| command["name"].as_str().unwrap().to_string())
            .collect()
    })
    .collect()
}

/// What each command answers in a session of [`served`] that nobody has prompted.
pub(crate) const ANSWERS: [(&str, &str); 8] = [
    ("/undo", "Nothing to undo."),
    (
        "/compact",
        "Nothing to compact: the conversation is short enough as it is.",
    ),
    (
        "/plan",
        "Mode: plan. The agent reads and plans; it changes nothing in this mode.\n\nNo plan yet.",
    ),
    ("/context", "branch: \"main\""),
    (
        "/status",
        "Mode: plan\nMessages: 0\nBackground jobs: 0\nWaiting messages: 0\nCost: $0.0000",
    ),
    ("/skills", "review: Review a change\nundo: Not this one"),
    (
        "/status now",
        "/status takes nothing after it. Usage: /status",
    ),
    (
        "/plan ",
        "Mode: plan. The agent reads and plans; it changes nothing in this mode.\n\nNo plan yet.",
    ),
];

/// `text` without the line about the sandbox, which differs from machine to machine.
pub(crate) fn on_any_machine(text: &str) -> String {
    let lines = text.lines().filter(|line| !line.starts_with("Sandbox: "));
    lines.collect::<Vec<_>>().join("\n")
}

fn planning(plan: &str) -> String {
    format!("{PLANNING}\n\n{plan}")
}

/// The workspace the suites of the adapters run the commands in.
pub(crate) fn served() -> Bench {
    Bench {
        context: vec![("branch".into(), json!("main"))],
        ..with_skills(&[("review", "Review a change"), ("undo", "Not this one")])
    }
}

const ALL: [&str; 6] = ["undo", "compact", "plan", "context", "status", "skills"];

#[tokio::test]
async fn a_command_is_a_turn_that_the_conversation_has_nothing_of() {
    let bench = Bench {
        context: vec![
            ("mode".into(), json!("auto")),
            ("list".into(), json!([1, 2])),
        ],
        ..with_skills(&[("review", "Review a change"), ("two words", "Spaces")])
    };
    let (host, model) = bench_host(vec![response(Some("hello"), vec![])], bench);
    let session = host.start_session(commands_are(true)).await.unwrap();
    assert_eq!(say(&session, "/plan").await, planning("No plan yet."));
    session.set_mode("auto").unwrap();
    assert_eq!(host.info(session.id()).unwrap().title, None);
    turn(&session, text("hi")).await;
    let before = session.history();
    let title = host.info(session.id()).unwrap().title;

    assert_eq!(
        say(&session, "/context").await,
        "mode: \"auto\"\nlist: [1,2]"
    );
    assert_eq!(
        say(&session, "/skills").await,
        "review: Review a change\ntwo words: Spaces"
    );
    let status = say(&session, "/status").await;
    let status = on_any_machine(&status);
    let expected = "Mode: auto\nMessages: 2\nBackground jobs: 0\nWaiting messages: 0\nCost: ";
    assert!(status.starts_with(expected), "{status}");
    session.set_mode("readonly").unwrap();
    let status = say(&session, "/status").await;
    assert!(status.starts_with("Mode: readonly\n"), "{status}");

    assert_eq!(model.requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(session.history(), before);
    assert_eq!(host.info(session.id()).unwrap().title, title);
    let log = log(&host, &session);
    // only the turn that asked the model has a checkpoint
    let checkpoints = log
        .iter()
        .filter(|event| event.kind == "checkpoint_created");
    assert_eq!(checkpoints.count(), 1);

    // The model's next request has none of it either.
    turn(&session, text("go on")).await;
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("hi") && asked.contains("go on"));
    for word in ["/context", "/status", "two words"] {
        assert!(!asked.contains(word), "{word} in {asked}");
    }
}

#[tokio::test]
async fn an_undone_turn_leaves_the_conversation_also_after_a_compaction_and_a_load() {
    let long = "a long answer ".repeat(4_000);
    let script = vec![
        response(Some(&long), vec![]),
        response(Some("second"), vec![]),
        response(Some("the summary"), vec![]),
        response(Some("third"), vec![]),
    ];
    let (host, model) = bench_host(script, Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    turn(&session, text("one")).await;
    let before = session.history();
    turn(&session, text("two")).await;
    assert!(say(&session, "/compact").await.starts_with("Compacted"));
    let id = session.id().to_string();
    session.close().await;
    let session = host.load_session(&id, None).await.unwrap().session;
    let undo = say(&session, "/undo").await;
    assert!(
        undo.contains("Went back to before the latest turn."),
        "{undo}"
    );
    assert_eq!(session.history(), before);
    session.close().await;
    let session = host.load_session(&id, None).await.unwrap().session;
    assert_eq!(session.history(), before);
    turn(&session, text("three")).await;
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("one") && asked.contains("three"));
    assert!(!asked.contains("two") && !asked.contains("the summary"));
}

#[tokio::test]
async fn an_undo_cancelled_before_it_begins_changes_nothing() {
    let (host, _) = bench_host(vec![response(Some("first"), vec![])], Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    turn(&session, text("one")).await;
    let before = session.history();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let undo = session.undo_turn(&cancel).await;
    assert_eq!(undo, "Not undone, nothing was changed: it was cancelled");
    assert_eq!(session.history(), before);
    let restored = |session: &Session| {
        let log = log(&host, session);
        log.iter().any(|event| event.kind == "checkpoint_restored")
    };
    assert!(!restored(&session));
    say(&session, "/undo").await;
    assert!(restored(&session) && session.history() != before);
}

#[tokio::test]
async fn a_compaction_and_a_command_are_of_their_session_only() {
    let long = "a long answer ".repeat(4_000);
    let script = [&*long, "second", "of the other", "the summary"];
    let script = script.map(|answer| response(Some(answer), vec![]));
    let (host, _) = bench_host(script.to_vec(), Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    let other = host.start_session(commands_are(true)).await.unwrap();
    turn(&session, text("one")).await;
    turn(&session, text("two")).await;
    turn(&other, text("hi")).await;
    let before = other.history();
    let (compact, status) = tokio::join!(say(&session, "/compact"), say(&other, "/status"));
    assert!(compact.starts_with("Compacted"), "{compact}");
    assert!(status.contains("Messages: 2\n"), "{status}");
    assert_eq!(other.history(), before);
    let compactions = log(&host, &other)
        .iter()
        .filter(|event| event.kind.starts_with("compaction"))
        .count();
    assert_eq!(compactions, 0);
}

#[tokio::test]
async fn a_command_needs_no_agent_and_an_empty_workspace_says_so() {
    let (host, _) = host_with(Arc::new(NoAgent));
    let session = host.start_session(commands_are(true)).await.unwrap();
    let nothing = "The context store is empty.";
    assert_eq!(say(&session, "/context").await, nothing);
    let none = "No workspace skills found.";
    assert_eq!(say(&session, "/skills").await, none);
    let undo = say(&session, "/undo").await;
    assert!(undo.starts_with("Nothing to undo"), "{undo}");
    // One that fails says why, and the turn ends like any other.
    let compact = say(&session, "/compact").await;
    assert_eq!(
        compact,
        "Not compacted, the conversation is as it was: no key"
    );
}

#[tokio::test]
async fn text_that_is_no_known_command_and_any_text_without_the_option_goes_to_the_model() {
    let (host, model) = bench_host(vec![], with_skills(&[("review", "Review a change")]));
    let session = host.start_session(commands_are(true)).await.unwrap();
    let texts = ["/usr/bin/x fails", "/undo/this", "/unknown", "see /status"];
    for line in texts {
        let events = turn(&session, text(line)).await;
        assert_eq!(events[0].payload["source"], "prompt", "{line}");
        assert!(events[0].payload.get("command").is_none());
        let asked = model.seen.lock().last().unwrap().history.clone();
        assert!(asked.contains(line), "{line}: {asked}");
    }
    let off = host.start_session(commands_are(false)).await.unwrap();
    let events = turn(&off, text("/status")).await;
    assert_eq!(events[0].payload["source"], "prompt");
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("/status"));
    assert!(announced(&host, &off).is_empty());
    let unset = host.start_session(Default::default()).await.unwrap();
    let events = turn(&unset, text("/status")).await;
    assert_eq!(events[0].payload["source"], "prompt");
}

#[tokio::test]
async fn a_command_refuses_what_it_does_not_take() {
    let (host, _) = bench_host(vec![], Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    for name in ["undo", "context", "status", "skills"] {
        let usage = format!("/{name} takes nothing after it. Usage: /{name}");
        assert_eq!(say(&session, &format!("/{name} now")).await, usage);
        // Another part of the message counts as well.
        let parts = [text(&format!("/{name}")), text("and this")].concat();
        assert_eq!(said(&turn(&session, parts).await, name), usage);
    }
    let parts = [text("/compact"), text("the names")].concat();
    let events = turn(&session, parts).await;
    let usage = "/compact takes only text. Usage: /compact [what the summary must keep]";
    assert_eq!(said(&events, "compact"), usage);
}

#[tokio::test]
async fn plan_shows_the_presented_plan_and_the_steps() {
    let (host, _) = bench_host(vec![], Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    let steps = json!({"entries": [
        {"content": "read", "priority": "medium", "status": "completed"},
        {"content": "write", "priority": "medium", "status": "in_progress"},
        {"content": "test", "priority": "medium", "status": "pending"},
    ]});
    session.emit_made_up("plan", steps);
    let list = "- [x] read\n- [/] write\n- [ ] test";
    assert_eq!(say(&session, "/plan").await, planning(list));
    let plan = json!({
        "request_id": "p1", "revision": 2, "text": "# Do it", "state": "presented",
        "updated_at": "2026-01-01T00:00:00Z",
    });
    let plan = serde_json::from_value(plan).unwrap();
    let set = session.commit::<_, UiError>(|state, _| {
        state.plan = Some(plan);
        Ok(())
    });
    set.unwrap();
    let expected = format!("Plan 2 (presented):\n\n# Do it\n\n{list}");
    assert_eq!(say(&session, "/plan").await, planning(&expected));
}

#[tokio::test]
async fn plan_shows_no_steps_of_an_undone_turn() {
    let planned = |id: &str, title: &str| {
        let steps = json!({"steps": [{"title": title, "status": "pending"}]});
        response(None, vec![call(id, "update_plan", steps)])
    };
    let model = ScriptModel::new(vec![
        planned("c1", "first"),
        response(Some("done"), vec![]),
        planned("c2", "second"),
        response(Some("done"), vec![]),
    ]);
    let tool = FixedTool::new("update_plan", true, "noted");
    let agent = TestFactory::new(model, vec![tool]);
    let factory = WithWorkspace(agent, Arc::new(Bench::default()));
    let (host, _) = host_with(Arc::new(factory));
    let session = host.start_session(commands_are(true)).await.unwrap();
    turn(&session, text("one")).await;
    turn(&session, text("two")).await;
    assert_eq!(say(&session, "/plan").await, planning("- [ ] second"));
    say(&session, "/undo").await;
    assert_eq!(say(&session, "/plan").await, planning("- [ ] first"));
    say(&session, "/undo").await;
    say(&session, "/undo").await;
    assert_eq!(say(&session, "/plan").await, planning("No plan yet."));
}

/// An agent whose input guardrail refuses "forbidden"; it notes the mode each agent is built for.
struct Guarded(Arc<dyn SessionFactory>, Arc<parking_lot::Mutex<Vec<Mode>>>);

impl SessionFactory for Guarded {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.1.lock().push(build.mode);
        let mut agent = self.0.build_turn(build)?;
        agent.config.guardrails.input = vec![crate::interceptors::GuardrailChecker::new(
            vec![],
            vec!["forbidden".into()],
        )];
        Ok(agent)
    }
}

#[tokio::test]
async fn a_prompt_that_is_not_accepted_leaves_the_mode() {
    let model = ScriptModel::new(vec![response(Some("planned"), vec![])]);
    let built = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let agent = Guarded(TestFactory::new(model, vec![]), built.clone());
    let factory = WithWorkspace(Arc::new(agent), Arc::new(Bench::default()));
    let (host, _) = host_with(Arc::new(factory));
    let session = host.start_session(commands_are(true)).await.unwrap();

    let refused = session.prompt(text("/plan a forbidden word")).await;
    let error = refused.err().expect("refused");
    assert_eq!(error.details["kind"], "guardrail_violation");
    assert_eq!(session.mode(), Mode::Auto);

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let asked = session.start_prompt(text("/plan later"), &cancelled, "t".into(), None);
    assert!(asked.await.is_err());
    assert_eq!(session.mode(), Mode::Auto);
    assert!(modes(&log(&host, &session)).is_empty());

    // one that is accepted is built for the mode and enters it
    built.lock().clear();
    turn(&session, text("/plan add a flag")).await;
    assert_eq!(*built.lock(), [Mode::Plan]);
    assert_eq!(session.mode(), Mode::Plan);
    assert_eq!(modes(&log(&host, &session)), ["plan"]);
}

/// No agent can be built for the mode `plan`.
struct NoPlanAgent(Arc<dyn SessionFactory>);

impl SessionFactory for NoPlanAgent {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        match build.mode {
            Mode::Plan => Err(UiError::invalid_argument("no planner")),
            _ => self.0.build_turn(build),
        }
    }
}

/// A turn that no agent can be built for fails, and leaves the mode: sent at once or from the queue.
#[tokio::test]
async fn plan_with_a_task_leaves_the_mode_when_no_agent_can_be_built() {
    let agent = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let factory = WithWorkspace(Arc::new(NoPlanAgent(agent)), Arc::new(Bench::default()));
    let (host, _) = host_with(Arc::new(factory));
    let session = host.start_session(commands_are(true)).await.unwrap();
    let events = turn(&session, text("/plan fix the bug")).await;
    assert!(events.iter().any(|event| event.kind == "error"));
    assert_eq!(session.mode(), Mode::Auto);

    let mut reader = session.events(None);
    enqueue(&session, "/plan fix the other", Delivery::Queue).await;
    let ended = |events: &[CoreEvent]| events.iter().filter(|e| e.kind == "turn_end").count();
    let mut seen = Vec::new();
    while ended(&seen) < 2 {
        seen.push(reader.next().await.expect("the session is open"));
    }
    assert_eq!(session.mode(), Mode::Auto);
    assert!(modes(&log(&host, &session)).is_empty());
}

fn modes(events: &[CoreEvent]) -> Vec<&str> {
    let changed = events.iter().filter(|event| event.kind == "mode_changed");
    changed
        .map(|event| event.payload["mode"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn plan_enters_the_mode_and_a_task_after_it_is_planned_there() {
    let script = vec![
        response(Some("first a, then b"), vec![]),
        response(Some("and c"), vec![]),
    ];
    let (host, model) = bench_host(script, Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    let events = turn(&session, text("/plan add a flag")).await;
    let start = events.iter().find(|e| e.kind == "turn_start").unwrap();
    assert_eq!(start.payload["source"], "command");
    assert_eq!(start.payload["command"], "plan");
    assert_eq!(start.payload["prompt"][0]["text"], "/plan add a flag");
    assert_eq!(session.mode(), Mode::Plan);
    assert_eq!(modes(&log(&host, &session)), ["plan"]);
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("add a flag") && !asked.contains("/plan"));

    // A waiting one enters the mode as its turn comes, not before.
    session.set_mode("auto").unwrap();
    enqueue(&session, "/plan and a test", Delivery::Queue).await;
    assert_eq!(
        turns(&host, &session, 2).await,
        [
            started("command", "/plan add a flag"),
            started("command", "/plan and a test")
        ]
    );
    assert_eq!(modes(&log(&host, &session)), ["plan", "auto", "plan"]);

    // The mode is not told again where the session is in it.
    say(&session, "/plan").await;
    assert_eq!(modes(&log(&host, &session)).len(), 3);
}

#[tokio::test]
async fn status_says_the_sandbox_the_trust_the_queue_and_the_cost() {
    let dir = tempfile::tempdir().unwrap();
    let folder = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let folder = folder.join("project");
    std::fs::create_dir_all(folder.join(".ish")).unwrap();
    let asks = r#"{"rules": [{"kind": "edit", "path": "src", "effect": "allow"}]}"#;
    std::fs::write(folder.join(".ish/settings.json"), asks).unwrap();
    let agent = TestFactory::new(ScriptModel::new(vec![]), vec![]);
    let host = SessionHost::new(crate::session::SessionHostConfig {
        store: Arc::new(crate::session::SessionStore::open(&dir.path().join("own/s.db")).unwrap()),
        factory: Arc::new(WithWorkspace(agent, Arc::new(Bench::default()))),
        jobs: crate::session::ProcessJobs::new(),
    });
    let options = SessionOptions {
        cwd: Some(folder.to_string_lossy().into_owned()),
        settings: SettingsChange {
            settings_files: Some(true),
            ..commands_are(true).settings
        },
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let held = session.commit::<_, UiError>(|state, _| {
        state.queue.add(text("later"), Delivery::Queue).unwrap();
        state
            .queue
            .hold(crate::session::queue::HoldReason::Cancelled);
        Ok(())
    });
    held.unwrap();
    let sandbox = session.sandbox_state();
    // (A prompt would let the queue go on.)
    let status = session.status_text();
    assert!(
        status.contains(&format!("\nSandbox: {}", sandbox.mode.as_str())),
        "{status}"
    );
    assert_eq!(status.contains("not enforced"), sandbox.is_open());
    let trust = format!("\nSettings of {}: untrusted\n", folder.display());
    assert!(status.contains(&trust), "{status}");
    assert!(
        status.ends_with("\nWaiting messages: 1 (held)\nCost: $0.0000"),
        "{status}"
    );
}

#[test]
fn what_of_the_sandbox_does_not_hold_is_said() {
    use ish_data_plane::events::{SandboxMode, SandboxReason};
    let open = SandboxState::without_backend(SandboxMode::Workspace, SandboxReason::NoBackend);
    assert_eq!(
        sandbox_text(&open),
        "workspace (not enforced for files and network: no backend)"
    );
    let off = SandboxState::without_backend(SandboxMode::Off, SandboxReason::NoBackend);
    assert_eq!(sandbox_text(&off), "off");
    let elsewhere = [
        (
            SandboxMode::Container,
            "container",
            "a container without network",
        ),
        (
            SandboxMode::ContainerNetwork,
            "container_network",
            "a container with network",
        ),
        (
            SandboxMode::App,
            "app",
            "the sandbox the application supplies",
        ),
    ];
    for (mode, name, place) in elsewhere {
        let state = SandboxState {
            mode,
            ..off.clone()
        };
        let text = format!("{name} (commands and file tools run in {place})");
        assert_eq!(sandbox_text(&state), text);
    }
    use ish_data_plane::events::SandboxLimit::{FileMetadataWritable, KeysReadable};
    let (mode, files) = (SandboxMode::Workspace, FilesConfinement::Enforced);
    let limits = vec![KeysReadable, FileMetadataWritable];
    let state = SandboxState {
        mode,
        files,
        network: NetworkConfinement::Enforced,
        limits,
        ..off
    };
    let said = sandbox_text(&state);
    assert!(
        said.starts_with("workspace; this Linux") && said.contains("your keys"),
        "{said}"
    );
}

#[tokio::test]
async fn a_skill_command_is_a_prompt_that_names_the_skill_and_the_arguments() {
    let skills = [("review", "Review a change"), ("undo", "Not this one")];
    let (host, model) = bench_host(vec![], with_skills(&skills));
    let session = host.start_session(commands_are(true)).await.unwrap();
    let line = "/review the\nlatest change";
    let events = turn(&session, [text(line), text("and this")].concat()).await;
    let start = &events[0].payload;
    assert_eq!(start["source"], "command");
    assert_eq!(start["command"], "review");
    assert_eq!(start["prompt"][0]["text"], line);
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("activate_skill") && asked.contains("latest change"));
    assert!(asked.contains("and this") && !asked.contains("/review"));
    let prompt = with_skills(&skills).skill_prompt("review", "the\nlatest change");
    assert!(prompt.contains("\"review\"") && prompt.ends_with("\n\nthe\nlatest change"));
    let bare = with_skills(&skills).skill_prompt("review", "");
    assert_eq!(bare.lines().count(), 1, "{bare}");

    // A skill never takes the name of a command.
    let undo = say(&session, "/undo").await;
    assert!(
        undo.contains("Went back to before the latest turn."),
        "{undo}"
    );
    let told = announced(&host, &session);
    assert_eq!(told, [[&ALL[..], &["review"]].concat()]);
}

/// A message that cannot be read is not left out of the summary in silence.
#[tokio::test]
async fn a_conversation_that_cannot_be_read_is_not_compacted() {
    let long = "a long answer ".repeat(4_000);
    let script = vec![
        response(Some(&long), vec![]),
        response(Some("second"), vec![]),
        response(Some("the summary"), vec![]),
    ];
    let (host, _) = bench_host(script, Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    turn(&session, text("one")).await;
    turn(&session, text("two")).await;
    let unreadable = json!({"role": 7});
    session.state.lock().history.insert(1, unreadable.into());
    let before = session.history();
    let said = say(&session, "/compact").await;
    assert!(said.starts_with("Not compacted"), "{said}");
    assert_eq!(session.history(), before);
}

#[tokio::test]
async fn compact_runs_the_sessions_compaction_with_the_arguments_as_instructions() {
    let long = "a long answer ".repeat(4_000);
    let script = vec![
        response(Some(&long), vec![]),
        response(Some("second"), vec![]),
        response(Some("the summary"), vec![]),
    ];
    let (host, model) = bench_host(script, Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    assert_eq!(
        say(&session, "/compact").await,
        "Nothing to compact: the conversation is short enough as it is."
    );
    for prompt in ["first", "next"] {
        turn(&session, text(prompt)).await;
    }
    let too_long = say(&session, &format!("/compact {}", "x".repeat(4_001))).await;
    assert!(too_long.contains("at most 4000 characters"), "{too_long}");
    let events = turn(&session, text("/compact keep every file name")).await;
    let said = said(&events, "compact");
    assert!(said.starts_with("Compacted the conversation: "), "{said}");
    assert!(
        said.contains("The summary used 10 prompt and 5 completion tokens"),
        "{said}"
    );
    assert!(events.iter().any(|event| event.kind == "compaction"));
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("keep every file name"), "{asked}");
    let history = json!(session.history()).to_string();
    assert!(history.contains("the summary") && !history.contains(&long));
}

/// A session in a turn that waits in a tool until it is let go.
async fn busy() -> (
    SessionHost,
    Arc<ScriptModel>,
    Arc<Session>,
    Arc<tokio::sync::Notify>,
) {
    let (started, release) = (Arc::new(tokio::sync::Notify::new()), Default::default());
    let model = ScriptModel::new(vec![
        response(None, vec![call("c1", "bash", json!({}))]),
        response(Some("worked"), vec![]),
        response(Some("after"), vec![]),
    ]);
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: Arc::clone(&release),
    });
    let agent = TestFactory::new(model.clone(), vec![tool]);
    let bench = Arc::new(with_skills(&[("review", "Review a change")]));
    let (host, _) = host_with(Arc::new(WithWorkspace(agent, bench)));
    let session = host.start_session(commands_are(true)).await.unwrap();
    let running = started.notified();
    drop(session.prompt(text("work")).await.unwrap());
    running.await;
    (host, model, session, release)
}

async fn enqueue(session: &Arc<Session>, line: &str, delivery: Delivery) -> Enqueued {
    let request = EnqueueRequest {
        parts: text(line),
        delivery,
        message_id: Some(line.trim_start_matches('/').replace(' ', "-")),
    };
    session.enqueue(request).await.unwrap()
}

/// How the log says each turn started, once `count` of them have ended.
async fn turns(host: &SessionHost, session: &Session, count: usize) -> Vec<(String, String)> {
    let ended = async {
        loop {
            let log = log(host, session);
            if log.iter().filter(|e| e.kind == "turn_end").count() == count {
                return log;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    };
    let time = std::time::Duration::from_secs(20);
    let log = tokio::time::timeout(time, ended).await.unwrap();
    let starts = log.iter().filter(|e| e.kind == "turn_start");
    starts
        .map(|event| {
            let word = |value: &Value| value.as_str().unwrap_or_default().to_string();
            let start = &event.payload;
            (word(&start["source"]), word(&start["prompt"][0]["text"]))
        })
        .collect()
}

fn started(source: &str, line: &str) -> (String, String) {
    (source.into(), line.into())
}

#[tokio::test]
async fn a_command_in_a_running_turn_is_refused() {
    let (host, _, session, release) = busy().await;
    for line in ["/status", "/undo", "/compact", "/review"] {
        let refused = session.prompt(text(line)).await.err().unwrap();
        assert_eq!(refused.code, UiErrorCode::TurnRunning, "{line}");
    }
    release.notify_one();
    let ran = turns(&host, &session, 1).await;
    assert_eq!(ran, [started("prompt", "work")]);
}

#[tokio::test]
async fn a_waiting_command_runs_in_its_place_and_a_steered_one_waits() {
    let (host, model, session, release) = busy().await;
    let steered = enqueue(&session, "/status", Delivery::Steer).await;
    assert_eq!(
        (steered.state, steered.position),
        (EnqueueState::Waiting, Some(0))
    );
    enqueue(&session, "more", Delivery::Queue).await;
    enqueue(&session, "/context", Delivery::Queue).await;
    // A change of a waiting message makes no steered command either.
    let change = |parts: Option<&str>, delivery| QueuedChange {
        parts: parts.map(text),
        delivery,
        position: None,
    };
    let steer = Some(Delivery::Steer);
    let changed = session.update_message("context", change(None, steer)).await;
    assert_eq!(changed.unwrap().delivery, Delivery::Queue);
    // (It was ahead of the queue, and stays there.)
    enqueue(&session, "last", Delivery::Steer).await;
    let changed = session
        .update_message("last", change(Some("/plan"), None))
        .await;
    assert_eq!(changed.unwrap().delivery, Delivery::Queue);
    release.notify_one();
    let expected = [
        started("prompt", "work"),
        started("command", "/plan"),
        started("command", "/status"),
        started("queue", "more"),
        started("command", "/context"),
    ];
    assert_eq!(turns(&host, &session, 5).await, expected);
    assert!(session.queue().unwrap().messages.is_empty());
    let log = log(&host, &session);
    let status = log.iter().find(|e| e.payload["command"] == "status");
    assert_eq!(status.unwrap().payload["message_id"], "status");
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("more"));
    assert!(!asked.contains("/status") && !asked.contains("Mode: auto"));
}

#[tokio::test]
async fn the_commands_are_told_once_and_again_when_they_change() {
    let dir = tempfile::tempdir().unwrap();
    let open = |bench: Bench| {
        let agent = TestFactory::new(ScriptModel::new(vec![]), vec![]);
        SessionHost::new(crate::session::SessionHostConfig {
            store: Arc::new(crate::session::SessionStore::open(&dir.path().join("s.db")).unwrap()),
            factory: Arc::new(WithWorkspace(agent, Arc::new(bench))),
            jobs: crate::session::ProcessJobs::new(),
        })
    };
    let host = open(Bench::default());
    let session = host.start_session(commands_are(true)).await.unwrap();
    let id = session.id().to_string();
    assert_eq!(announced(&host, &session), [ALL.to_vec()]);
    let told = log(&host, &session);
    let told = told
        .iter()
        .find(|e| e.kind == "available_commands")
        .unwrap();
    assert_eq!(
        told.payload["commands"][1],
        json!({
            "name": "compact",
            "description": "Replace the older conversation with a summary",
            "input_hint": "what the summary must keep",
            "kind": "builtin",
        })
    );
    say(&session, "/status").await;
    host.load_session(&id, None).await.unwrap();
    assert_eq!(announced(&host, &session).len(), 1);
    session.close().await;
    drop((session, host));

    // Another process: the option and the turn are still there, and the new skill is told.
    let host = open(with_skills(&[("review", "Review a change")]));
    let session = host.load_session(&id, None).await.unwrap().session;
    let with_skill = [&ALL[..], &["review"]].concat();
    assert_eq!(
        announced(&host, &session),
        [ALL.to_vec(), with_skill.clone()]
    );
    assert_eq!(session.history(), Vec::<Value>::new());
    assert_eq!(
        turns(&host, &session, 1).await,
        [started("command", "/status")]
    );
    assert_eq!(say(&session, "/plan").await, planning("No plan yet."));

    // Switched off, there is none; it stays so.
    let off = crate::session::LoadOptions {
        settings: commands_are(false).settings,
        ..Default::default()
    };
    host.load_session_with(&id, off).await.unwrap();
    host.load_session(&id, None).await.unwrap();
    let none = Vec::new();
    assert_eq!(announced(&host, &session), [ALL.to_vec(), with_skill, none]);
    let events = turn(&session, text("/status")).await;
    assert_eq!(events[0].payload["source"], "prompt");
}

/// An agent with a key.
struct Keyed(WithWorkspace);

impl SessionFactory for Keyed {
    fn build_turn(&self, build: &TurnBuild<'_>) -> Result<TurnAgent, UiError> {
        self.0.build_turn(build)
    }
    fn workspace(&self, context: &SessionContext) -> Arc<dyn WorkspaceCommands> {
        self.0.workspace(context)
    }
    fn secrets(&self) -> Vec<String> {
        vec!["sk-0123456789abcdef".into()]
    }
}

#[tokio::test]
async fn a_command_shows_stores_and_sends_no_secret() {
    let long = "a long answer ".repeat(4_000);
    let model = ScriptModel::new(vec![
        response(Some(&long), vec![]),
        response(Some("second"), vec![]),
        response(Some("the summary"), vec![]),
    ]);
    let bench = Bench {
        context: vec![("login".into(), json!("sk-0123456789abcdef"))],
        ..Bench::default()
    };
    let agent = TestFactory::new(model.clone(), vec![]);
    let (host, _) = host_with(Arc::new(Keyed(WithWorkspace(agent, Arc::new(bench)))));
    let session = host.start_session(commands_are(true)).await.unwrap();
    for prompt in ["first", "next"] {
        turn(&session, text(prompt)).await;
    }
    assert!(say(&session, "/context").await.starts_with("login: "));
    let compact = say(&session, "/compact keep sk-0123456789abcdef safe").await;
    assert!(compact.starts_with("Compacted"), "{compact}");
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("safe"));
    for place in [asked, json!(log(&host, &session)).to_string()] {
        assert!(!place.contains("sk-0123456789abcdef"));
    }
}

#[tokio::test]
async fn a_cancelled_compact_ends_its_turn_as_cancelled() {
    let long = "a long answer ".repeat(4_000);
    let model = Arc::new(Stuck {
        script: ScriptModel::new(vec![
            response(Some(&long), vec![]),
            response(Some("second"), vec![]),
        ]),
        asked: tokio::sync::Notify::new(),
    });
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = host.start_session(commands_are(true)).await.unwrap();
    for prompt in ["first", "next"] {
        turn(&session, text(prompt)).await;
    }
    let before = session.state.lock().history.clone();
    let asked = model.asked.notified();
    let running = session.prompt(text("/compact")).await.unwrap();
    asked.await;
    // A copy taken meanwhile has nothing of the command, whatever it has done by then.
    let changed = session.commit::<_, UiError>(|state, _| {
        let summary = json!({"role": "user", "content": "the summary"});
        state.rewrite_history(vec![summary.into()]);
        Ok(())
    });
    changed.unwrap();
    let copied = host
        .inner
        .store
        .fork(session.id(), "copy", ForkPoint::Whole);
    copied.unwrap();
    let copy = host.inner.store.load_state("copy").unwrap().unwrap();
    assert_eq!(copy.history, before);
    let restored = session.commit::<_, UiError>(|state, _| {
        state.rewrite_history(before.clone());
        Ok(())
    });
    restored.unwrap();
    session.cancel();
    running.finish().await;
    let log = log(&host, &session);
    assert_eq!(log.last().unwrap().payload["stop_reason"], "cancelled");
    assert_eq!(session.state.lock().history, before);
}

/// Plays its script, and then never answers.
struct Stuck {
    script: Arc<ScriptModel>,
    asked: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl crate::models::ModelBackend for Stuck {
    async fn generate(
        &self,
        history: &[crate::types::ChatMessage],
    ) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }
    async fn generate_with_tools(
        &self,
        history: &[crate::types::ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        if self.script.seen.lock().len() == 2 {
            self.asked.notify_one();
            std::future::pending::<()>().await;
        }
        self.script.generate_with_tools(history, tools).await
    }
}

//! The slash commands: which text is one, what is listed, and what each does in a session.

use super::*;
use crate::session::tests::{call, host_with, response, text, ScriptModel, TestFactory, WaitTool};
use parking_lot::Mutex;
use serde_json::json;

/// A workspace with what a test puts in it.
#[derive(Default)]
struct Bench {
    skills: Vec<(&'static str, &'static str)>,
    context: Vec<(String, Value)>,
    plan: Option<String>,
    undone: Mutex<usize>,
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
    fn plan(&self) -> Option<String> {
        self.plan.clone()
    }
    fn undo(&self) -> Undone {
        *self.undone.lock() += 1;
        Undone {
            text: "Restored.".into(),
            undone: true,
        }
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
    assert_eq!(hinted, ["compact", "review"]);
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

async fn say(host: &mut SessionCommands, line: &str) -> String {
    let call = parse(line, host.workspace()).expect(line);
    match run(call, host).await {
        CommandOutcome::Said(text) => text,
        other => panic!("{line}: {other:?}"),
    }
}

#[tokio::test]
async fn a_session_runs_every_command_without_the_model_seeing_it() {
    let model = ScriptModel::new(vec![response(Some("hello"), vec![])]);
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = host.start_session(Default::default()).await.unwrap();
    session.prompt(text("hi")).await.unwrap().finish().await;
    let before = session.history();

    let empty = Arc::new(Bench::default());
    let mut commands = SessionCommands::new(session.clone(), empty.clone());
    assert_eq!(say(&mut commands, "/plan").await, "No plan yet.");
    assert_eq!(
        say(&mut commands, "/context").await,
        "The context store is empty."
    );
    assert_eq!(
        say(&mut commands, "/skills").await,
        "No workspace skills found."
    );
    let status = say(&mut commands, "/status").await;
    assert_eq!(status, "Mode: auto\nMessages: 2\nBackground jobs: 0");
    assert_eq!(say(&mut commands, "/undo").await, "Restored.");
    assert_eq!(*empty.undone.lock(), 1);

    let full = Arc::new(Bench {
        context: vec![
            ("mode".into(), json!("auto")),
            ("list".into(), json!([1, 2])),
        ],
        plan: Some("- [x] **#1**: read [COMPLETED]".into()),
        ..with_skills(&[("review", "Review a change"), ("two words", "Spaces")])
    });
    let mut commands = SessionCommands::new(session.clone(), full);
    assert_eq!(
        say(&mut commands, "/plan").await,
        "- [x] **#1**: read [COMPLETED]"
    );
    assert_eq!(
        say(&mut commands, "/context").await,
        "mode: \"auto\"\nlist: [1,2]"
    );
    assert_eq!(
        say(&mut commands, "/skills").await,
        "review: Review a change\ntwo words: Spaces"
    );
    session.set_mode("readonly").unwrap();
    assert!(say(&mut commands, "/status")
        .await
        .starts_with("Mode: readonly\n"));

    assert_eq!(model.requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(session.history(), before);
}

#[tokio::test]
async fn a_skill_command_is_a_prompt_that_names_the_skill_and_the_arguments() {
    let (host, _) = host_with(TestFactory::new(ScriptModel::new(vec![]), vec![]));
    let session = host.start_session(Default::default()).await.unwrap();
    let bench = Arc::new(with_skills(&[("review", "Review a change")]));
    let mut commands = SessionCommands::new(session, bench);
    let call = parse("/review the\nlatest change", commands.workspace()).unwrap();
    let CommandOutcome::Prompt(prompt) = run(call, &mut commands).await else {
        panic!("a skill starts a turn");
    };
    assert!(prompt.contains("\"review\"") && prompt.contains("activate_skill"));
    assert!(prompt.ends_with("\n\nthe\nlatest change"), "{prompt}");
    let call = parse("/review", commands.workspace()).unwrap();
    let CommandOutcome::Prompt(prompt) = run(call, &mut commands).await else {
        panic!("a skill starts a turn");
    };
    assert_eq!(prompt.lines().count(), 1, "{prompt}");
}

#[tokio::test]
async fn compact_runs_the_sessions_compaction_with_the_arguments_as_instructions() {
    let long = "a long answer ".repeat(4_000);
    let model = ScriptModel::new(vec![
        response(Some(&long), vec![]),
        response(Some("second"), vec![]),
        response(Some("the summary"), vec![]),
    ]);
    let (host, _) = host_with(TestFactory::new(model.clone(), vec![]));
    let session = host.start_session(Default::default()).await.unwrap();
    let mut commands = SessionCommands::new(session.clone(), Arc::new(Bench::default()));
    assert_eq!(
        say(&mut commands, "/compact").await,
        "Nothing to compact: the conversation is short enough as it is."
    );
    for prompt in ["first", "next"] {
        session.prompt(text(prompt)).await.unwrap().finish().await;
    }
    let said = say(&mut commands, "/compact keep every file name").await;
    assert!(said.starts_with("Compacted the conversation: "), "{said}");
    assert!(
        said.contains("The summary used 10 prompt and 5 completion tokens"),
        "{said}"
    );
    let asked = model.seen.lock().last().unwrap().history.clone();
    assert!(asked.contains("keep every file name"), "{asked}");
    let history = json!(session.history()).to_string();
    assert!(history.contains("the summary") && !history.contains(&long));
}

#[tokio::test]
async fn undo_and_compact_wait_for_the_running_turn() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let model = ScriptModel::new(vec![response(None, vec![call("c1", "bash", json!({}))])]);
    let tool = Arc::new(WaitTool {
        started: started.clone(),
        release: release.clone(),
    });
    let (host, _) = host_with(TestFactory::new(model, vec![tool]));
    let session = host.start_session(Default::default()).await.unwrap();
    let bench = Arc::new(Bench::default());
    let mut commands = SessionCommands::new(session.clone(), bench.clone());
    let running = started.notified();
    let turn = session.prompt(text("work")).await.unwrap();
    running.await;
    let undo = say(&mut commands, "/undo").await;
    assert!(undo.starts_with("A turn is running"), "{undo}");
    assert_eq!(*bench.undone.lock(), 0);
    let compact = say(&mut commands, "/compact").await;
    assert!(
        compact
            .starts_with("Not compacted, the conversation is as it was: a turn is already running"),
        "{compact}"
    );
    release.notify_one();
    turn.finish().await;
    assert_eq!(say(&mut commands, "/undo").await, "Restored.");
}

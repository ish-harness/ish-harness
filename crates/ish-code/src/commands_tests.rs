//! The slash commands of the terminal session, and that a stored session's say the same.

use super::*;
use crate::agent::{create_coding_agent, CodingAgentOptions};
use crate::cli::interactive_loop;
use ish_data_plane::events::{ConfigOption, ContentPart};
use ish_data_plane::types::ModelResponse;
use ish_engine::plan::PlanStep;
use ish_engine::session::commands::{parse, parse_terminal, run, CommandOutcome, TerminalCall};
use ish_engine::session::{
    FnSessionFactory, NoJobs, Session, SessionHost, SessionHostConfig, SessionStore, TurnAgent,
};
use ish_models::{MockModel, ModelBackend};
use serde_json::json;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// A folder of the test's own, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = format!(
            "ish-code-commands-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let folder = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a call of the model comes to; `None`: it never answers.
type Answer = Box<dyn FnOnce() -> Option<Result<String, String>> + Send>;

/// Plays `answers`, then says "ok"; keeps every conversation and tool list it was sent.
#[derive(Default)]
struct Model {
    answers: Mutex<std::collections::VecDeque<Answer>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
    tools: Mutex<Vec<String>>,
}

impl Model {
    fn new(answers: Vec<Answer>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into()),
            ..Self::default()
        })
    }

    fn texts(&self) -> Vec<Vec<String>> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .map(|history| history.iter().map(ChatMessage::text).collect())
            .collect()
    }
}

fn says(text: impl Into<String>) -> Answer {
    let text = text.into();
    Box::new(|| Some(Ok(text)))
}

#[async_trait::async_trait]
impl ModelBackend for Model {
    async fn generate(&self, history: &[ChatMessage]) -> Result<ModelResponse, String> {
        self.generate_with_tools(history, &[]).await
    }

    async fn generate_with_tools(
        &self,
        history: &[ChatMessage],
        tools: &[Value],
    ) -> Result<ModelResponse, String> {
        self.seen.lock().unwrap().push(history.to_vec());
        self.tools.lock().unwrap().push(json!(tools).to_string());
        let mut reply = MockModel::new(Vec::new()).generate(&[]).await?;
        let answer = self.answers.lock().unwrap().pop_front();
        reply.content = Some(match answer.map(|answer| answer()) {
            None => "ok".into(),
            Some(Some(text)) => text?,
            Some(None) => std::future::pending().await,
        });
        reply.prompt_tokens = 70;
        reply.completion_tokens = 7;
        Ok(reply)
    }
}

fn agent(folder: &Folder, model: Arc<Model>) -> CodingAgent {
    let options = CodingAgentOptions {
        planner: true,
        skills: true,
        one_conversation: true,
        ..CodingAgentOptions::default()
    };
    create_coding_agent(model, &folder.0, options).unwrap()
}

fn add_skill(folder: &Folder, name: &str) {
    let skill = folder.0.join(".agents/skills").join(name);
    std::fs::create_dir_all(&skill).unwrap();
    let manifest = format!("---\nname: {name}\ndescription: Does {name}\n---\nDo it.\n");
    std::fs::write(skill.join("SKILL.md"), manifest).unwrap();
}

async fn said(host: &mut dyn CommandHost, line: &str) -> String {
    let call = parse(line, host.workspace()).expect(line);
    match run(call, host).await {
        CommandOutcome::Said(text) => text,
        CommandOutcome::Prompt(text) => format!("PROMPT {text}"),
    }
}

/// What a stored session's turn answers.
async fn answered(session: &Arc<Session>, prompt: &str) -> String {
    let parts = vec![ContentPart::Text {
        text: prompt.into(),
    }];
    let end = session.prompt(parts).await.unwrap().finish().await;
    let content = &end.unwrap().payload["result"]["content"];
    content.as_str().unwrap().to_string()
}

/// A turn in the terminal session's conversation.
async fn turn(conversation: &mut Conversation<'_>, prompt: &str) {
    let result = crate::cli::run_prompt(
        conversation.agent,
        prompt,
        false,
        Some(conversation.history.clone()),
        true,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    conversation.turn_done(result);
}

fn long() -> String {
    "a long answer ".repeat(4_000)
}

#[tokio::test]
async fn the_terminal_and_a_stored_session_say_the_same() {
    let folder = Folder::new("same");
    add_skill(&folder, "review");
    let model = Model::new(vec![says(long()), says("two"), says("the summary")]);
    let agent = agent(&folder, model);
    agent.plan.as_ref().unwrap().steps.write().push(PlanStep {
        id: "1".into(),
        description: "Read the code".into(),
        status: "completed".into(),
        note: None,
    });
    let interrupts = Interrupts::default();
    let mut terminal = Conversation::new(&agent, "m", "auto", &interrupts);

    let stored_model = Model::new(vec![says(long()), says("two"), says("the summary")]);
    let factory = {
        let model = stored_model.clone();
        let prompt = agent.system_prompt().to_string();
        let config = agent.runner().config.clone();
        let mut factory = FnSessionFactory::new(move |_| {
            Ok(TurnAgent {
                host: None,
                model: model.clone(),
                tools: vec![],
                config: config.clone(),
                system_prompt: Some(prompt.clone()),
            })
        });
        factory.options.push(ConfigOption {
            category: None,
            key: "model".into(),
            name: "Model".into(),
            description: "The model".into(),
            value_type: "string".into(),
            value: json!("m"),
            allowed_values: vec![],
        });
        factory.workspace = Arc::new(AgentCommands::new(&agent, &interrupts));
        factory
    };
    let host = SessionHost::new(SessionHostConfig {
        store: Arc::new(SessionStore::open_in_memory().unwrap()),
        factory: Arc::new(factory),
        jobs: Arc::new(NoJobs),
    });
    let options = serde_json::from_value(json!({
        "cwd": agent.workspace.display().to_string(),
        "commands": true
    }))
    .unwrap();
    let session = host.start_session(options).await.unwrap();

    for prompt in ["first", "second"] {
        turn(&mut terminal, prompt).await;
        answered(&session, prompt).await;
    }
    let expected = [
        (
            "/status",
            format!(
                "Workspace: {}\nMode: auto\nModel: m\nMessages: 4\nBackground jobs: 0",
                agent.workspace.display()
            ),
        ),
        ("/skills", "review: Does review".into()),
        (
            "/context",
            format!(
                "mode: \"auto\"\nworkspace: {}",
                json!(agent.workspace.to_string_lossy())
            ),
        ),
        ("/undo", "Nothing to undo.".into()),
    ];
    for (line, expected) in expected {
        let mut of_terminal = said(&mut terminal, line).await;
        let mut of_stored = answered(&session, line).await;
        if line == "/context" {
            // the store's order is its own
            for text in [&mut of_terminal, &mut of_stored] {
                let mut lines: Vec<&str> = text.lines().collect();
                lines.sort_unstable();
                *text = lines.join("\n");
            }
        }
        assert_eq!(of_terminal, expected, "{line}");
        assert_eq!(of_stored, expected, "{line}");
    }
    let prompt = said(&mut terminal, "/review it").await;
    assert!(prompt.starts_with("PROMPT Use the skill \"review\""));
    // (Each keeps the plan in a place of its own.)
    let plan = said(&mut terminal, "/plan").await;
    assert_eq!(plan, "- [x] **#1**: Read the code [COMPLETED]");

    let used = "The summary used 70 prompt and 7 completion tokens";
    let of_terminal = said(&mut terminal, "/compact").await;
    for compacted in [of_terminal, answered(&session, "/compact").await] {
        assert!(
            compacted.starts_with("Compacted the conversation: "),
            "{compacted}"
        );
        assert!(compacted.contains(used), "{compacted}");
    }
}

/// Types `lines` into a terminal session.
async fn typed(agent: &CodingAgent, lines: &str) {
    let workspace = agent.workspace.clone();
    interactive_loop(
        agent,
        &workspace,
        "m",
        "auto",
        Cursor::new(lines.as_bytes().to_vec()),
        &Interrupts::default(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn only_text_and_skills_reach_the_model() {
    let folder = Folder::new("loop");
    add_skill(&folder, "review");
    let model = Model::new(vec![]);
    let agent = agent(&folder, model.clone());
    typed(
        &agent,
        "/help\n/status\n/plan\n/context\n/skills\n/undo\n/compact\n/model\n/history\n/clear\n\
         /unknown word\n/usr/bin/env is a path\n/review the diff\n/exit\nnever read\n",
    )
    .await;
    let prompts: Vec<String> = model
        .texts()
        .iter()
        .map(|history| history.last().unwrap().clone())
        .collect();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert_eq!(prompts[0], "/unknown word");
    assert_eq!(prompts[1], "/usr/bin/env is a path");
    assert!(prompts[2].starts_with("Use the skill \"review\""));
    assert!(prompts[2].ends_with("the diff"));
}

#[tokio::test]
async fn compact_asks_the_model_for_a_summary_and_the_next_turn_goes_on_from_it() {
    let folder = Folder::new("compact");
    let model = Model::new(vec![says(long()), says("two"), says("THE SUMMARY")]);
    let agent = agent(&folder, model.clone());
    typed(
        &agent,
        "first\nsecond\n/compact keep every file name\nthird\n",
    )
    .await;
    let texts = model.texts();
    assert_eq!(texts.len(), 4, "a summary call and three turns");
    let asked = texts[2].join("\n");
    assert!(asked.contains("keep every file name"), "{asked}");
    assert!(
        asked.contains(&long()),
        "the summary is of the conversation"
    );
    let next = texts[3].join("\n");
    assert!(next.contains("THE SUMMARY") && next.ends_with("third"));
    assert!(!next.contains(&long()), "the older messages are gone");
    // The messages the summary replaced stay readable.
    let tools = model.tools.lock().unwrap();
    assert!(!tools[1].contains("ish_read_context_archive"));
    assert!(tools[3].contains("ish_read_context_archive"));
    let archives = agent.runner().config.context_archives.clone().unwrap();
    let archives = archives.lock();
    assert_eq!(archives.len(), 1);
    let (key, archive) = archives.iter().next().unwrap();
    assert!(next.contains(key.as_str()), "the summary names {key}");
    assert!(archive.contains("a long answer"));
}

/// As `ish code` itself builds its agent.
#[tokio::test]
async fn the_command_keeps_what_a_compaction_removed_readable() {
    const KEY_VAR: &str = "ISH_TEST_COMMANDS_KEY";
    let folder = Folder::new("whole");
    let model = Model::new(vec![says(long()), says("two"), says("THE SUMMARY")]);
    let workspace = folder.0.to_string_lossy().into_owned();
    let words = ["code", "--api-key-env", KEY_VAR, "--workspace", &workspace];
    let options = crate::cli::parse_options_from(words.into_iter().map(str::to_owned)).unwrap();
    let input = Cursor::new(b"first\nsecond\n/compact\nthird\n".to_vec());
    let env = |name: &str| (name == KEY_VAR).then(|| "fake-key-for-the-commands-test".into());
    let status = crate::cli::run_with_model(options, Some(model.clone()), input, &env).await;
    assert_eq!(status, 0);
    let tools = model.tools.lock().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(tools[3].contains("ish_read_context_archive"));
}

#[tokio::test]
async fn a_failed_or_cancelled_compaction_leaves_the_conversation_as_it_was() {
    let folder = Folder::new("failed");
    let interrupts = Interrupts::default();
    let pressed = interrupts.clone();
    let model = Model::new(vec![
        says(long()),
        says("two"),
        Box::new(|| Some(Err("Model API error (400): refused".into()))),
    ]);
    let agent = agent(&folder, model.clone());
    let mut conversation = Conversation::new(&agent, "m", "auto", &interrupts);
    turn(&mut conversation, "first").await;
    turn(&mut conversation, "second").await;
    assert_eq!(conversation.reported_tokens, Some(77));
    let before = json!(conversation.history);

    let failed = said(&mut conversation, "/compact").await;
    assert!(
        failed.starts_with("Not compacted, the conversation is as it was: "),
        "{failed}"
    );
    assert!(failed.contains("refused"), "{failed}");
    assert_eq!(json!(conversation.history), before);
    assert_eq!(conversation.reported_tokens, Some(77));

    model.answers.lock().unwrap().push_back(Box::new(move || {
        assert_eq!(pressed.interrupt(), crate::cli::Pressed::Cancelled);
        None
    }));
    assert_eq!(
        said(&mut conversation, "/compact").await,
        "Not compacted, the conversation is as it was: it was cancelled"
    );
    assert_eq!(json!(conversation.history), before);
    // Nothing runs any more: the next Ctrl-C ends the session.
    assert_eq!(interrupts.interrupt(), crate::cli::Pressed::Leave);
}

#[tokio::test]
async fn undo_after_a_compaction_brings_back_the_conversation_before_the_turn() {
    use crate::undo::tests::repo;
    let repo = repo();
    let model = Model::new(vec![says(long()), says("two"), says("THE SUMMARY")]);
    let options = CodingAgentOptions::default();
    let agent = create_coding_agent(model.clone(), &repo.0, options).unwrap();
    typed(&agent, "first\nsecond\n/compact\n/undo\nthird\n").await;
    let last = model.texts().pop().unwrap();
    assert!(last.iter().any(|text| text == "first"), "{}", last.len());
    assert!(!last
        .iter()
        .any(|text| text == "second" || text.contains("THE SUMMARY")));
}

#[test]
fn a_skill_of_the_folder_is_a_command_unless_a_built_in_has_its_name() {
    let folder = Folder::new("skills");
    for name in ["review", "undo", "help"] {
        add_skill(&folder, name);
    }
    let agent = agent(&folder, Model::new(vec![]));
    let commands = AgentCommands::new(&agent, &Interrupts::default());
    let offered = ish_engine::session::commands::advertised(&commands);
    let names: Vec<&str> = offered.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["undo", "compact", "plan", "context", "status", "skills", "review"]
    );
    assert!(matches!(
        parse_terminal("/help", &commands),
        Some(TerminalCall::Terminal { .. })
    ));
}

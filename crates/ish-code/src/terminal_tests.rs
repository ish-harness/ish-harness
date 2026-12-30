//! The terminal session by scripted input and output.

use super::*;
use crate::acp::{host, open_store};
use crate::cli::parse_options_from;
use ish_data_plane::events::ContentPart;
use ish_data_plane::types::{ModelResponse, ToolCall};
use ish_engine::session::commands::advertised;
use ish_engine::session::SessionStore;
use ish_models::ModelBackend;
use serde_json::{json, Value};
use std::io::{BufReader, Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;

const KEY_VAR: &str = "ISH_TEST_TERMINAL_KEY";

fn env() -> EnvFn {
    Arc::new(|name| (name == KEY_VAR).then(|| "fake-key-for-the-terminal-test".into()))
}

fn options(workspace: &Path, more: &[&str]) -> Options {
    let workspace = workspace.to_string_lossy();
    let words = ["code", "--api-key-env", KEY_VAR, "--workspace", &*workspace];
    let words = words.iter().chain(more).map(|word| word.to_string());
    parse_options_from(words).unwrap()
}

/// A terminal session over a store of its own, for the tests that look elsewhere than at what it
/// prints.
pub(crate) async fn typed(
    model: Arc<dyn ModelBackend>,
    workspace: &Path,
    mode: &str,
    input: impl BufRead + Send + 'static,
    interrupts: &Interrupts,
) -> Result<bool, String> {
    let options = options(workspace, &["--mode", mode]);
    let shared = Shared {
        interrupts: interrupts.clone(),
        ..Shared::default()
    };
    let store = SessionStore::open_in_memory().unwrap();
    let host = host(&options, env(), store, Some(model), Some(shared.clone()))?;
    run(&options, "m", &host, &shared, input, Screen::standard()).await
}

/// A folder of the test's own, removed when it ends, with the workspace and the store in it, and whether a person
/// types what its sessions read.
struct Folder(PathBuf, bool);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unique = format!(
            "ish-code-terminal-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let folder = Self(std::env::temp_dir().join(unique), false);
        std::fs::create_dir_all(folder.workspace()).unwrap();
        folder
    }

    fn workspace(&self) -> PathBuf {
        self.0.join("workspace")
    }

    /// The workspace's own settings, which allow a call.
    fn add_settings(&self, edits: &str) {
        let file = self.workspace().join(".ish/settings.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let rules = json!({"rules": [{"kind": "edit", "path": edits, "effect": "allow"}]});
        std::fs::write(file, rules.to_string()).unwrap();
    }

    fn trust(&self) -> TrustState {
        let options = self.options(&[]);
        let store = open_store(&options, &|_| None).unwrap();
        let host = host(&options, env(), store, None, None).unwrap();
        host.folder_trust(&self.workspace()).unwrap().state
    }

    fn add_skill(&self, name: &str) {
        let skill = self.workspace().join(".agents/skills").join(name);
        std::fs::create_dir_all(&skill).unwrap();
        let manifest = format!("---\nname: {name}\ndescription: Does {name}\n---\nDo it.\n");
        std::fs::write(skill.join("SKILL.md"), manifest).unwrap();
    }

    fn options(&self, more: &[&str]) -> Options {
        let config = self.0.join("config").to_string_lossy().into_owned();
        let own = ["--config-dir", &config, "--skills"];
        options(&self.workspace(), &[&own, more].concat())
    }

    /// The ids of the stored sessions.
    async fn stored(&self) -> Vec<String> {
        let options = self.options(&[]);
        let store = open_store(&options, &|_| None).unwrap();
        let host = host(&options, env(), store, None, None).unwrap();
        let rows = host.list_sessions().unwrap().into_iter();
        rows.map(|row| row.session_id).collect()
    }

    /// The user's settings file.
    fn settings(&self, settings: Value) {
        std::fs::create_dir_all(self.0.join("config")).unwrap();
        std::fs::write(self.0.join("config/settings.json"), settings.to_string()).unwrap();
    }

    /// Runs a terminal session with these flags, over the folder's store.
    async fn terminal(
        &self,
        more: &[&str],
        model: Arc<dyn ModelBackend>,
        input: impl BufRead + Send + 'static,
        interrupts: &Interrupts,
    ) -> Seen {
        let notes = Written::default();
        self.terminal_noting(more, model, input, interrupts, notes)
            .await
    }

    /// [`Folder::terminal`], with the notes written where the caller can read them meanwhile.
    async fn terminal_noting(
        &self,
        more: &[&str],
        model: Arc<dyn ModelBackend>,
        input: impl BufRead + Send + 'static,
        interrupts: &Interrupts,
        notes: Written,
    ) -> Seen {
        let options = self.options(more);
        let shared = Shared {
            interrupts: interrupts.clone(),
            ..Shared::default()
        };
        let store = open_store(&options, &|_| None).unwrap();
        let host = host(&options, env(), store, Some(model), Some(shared.clone())).unwrap();
        let answers = Written::default();
        let screen = Screen {
            answers: Box::new(answers.clone()),
            notes: Box::new(notes.clone()),
            person: self.1,
        };
        let session = run(&options, "m", &host, &shared, input, screen);
        let left = tokio::time::timeout(std::time::Duration::from_secs(60), session)
            .await
            .expect("the session ended");
        host.shutdown().await;
        Seen {
            left,
            answers: answers.text(),
            notes: notes.text(),
        }
    }

    async fn typed(&self, more: &[&str], model: Arc<Model>, lines: &str) -> Seen {
        let input = Cursor::new(lines.as_bytes().to_vec());
        let interrupts = Interrupts::default();
        self.terminal(more, model, input, &interrupts).await
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Written {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a person saw of a session.
struct Seen {
    left: Result<bool, String>,
    answers: String,
    notes: String,
}

/// What a call of the model comes to; `None`: it never answers.
type Answer = Box<dyn FnOnce() -> Option<Result<ModelResponse, String>> + Send>;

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

    /// The conversation of the last call, as one text.
    fn last(&self) -> String {
        self.texts().pop().expect("the model was asked").join("\n")
    }
}

fn reply(text: Option<&str>, calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content: text.map(str::to_owned),
        tool_calls: calls,
        prompt_tokens: 70,
        cached_prompt_tokens: 0,
        cache_write_tokens: 0,
        completion_tokens: 7,
        reasoning_tokens: 0,
        total_tokens: 77,
        latency_ms: 0.0,
        provider: None,
        model: None,
        estimated_cost_usd: None,
        cost_rate_provenance: None,
    }
}

fn says(text: impl Into<String>) -> Answer {
    let text = text.into();
    Box::new(move || Some(Ok(reply(Some(&text), vec![]))))
}

fn calls(name: &str, arguments: Value) -> Answer {
    let call = ToolCall {
        id: uuid(),
        name: name.into(),
        arguments,
    };
    Box::new(move || Some(Ok(reply(None, vec![call]))))
}

fn uuid() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("call-{}", NEXT.fetch_add(1, Ordering::SeqCst))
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
        let answer = self.answers.lock().unwrap().pop_front();
        match answer.map(|answer| answer()) {
            None => Ok(reply(Some("ok"), vec![])),
            Some(Some(answer)) => answer,
            Some(None) => std::future::pending().await,
        }
    }
}

/// Says that it waits as long as a provider asked, and answers.
struct Waits;

#[async_trait::async_trait]
impl ModelBackend for Waits {
    async fn generate(&self, _: &[ChatMessage]) -> Result<ModelResponse, String> {
        Ok(reply(Some("after the wait"), vec![]))
    }

    async fn call(
        &self,
        _: &[ChatMessage],
        _: &[Value],
        _: Option<&Value>,
        _: &ish_models::ModelCallOptions,
        on_event: &mut (dyn FnMut(ish_models::ModelEvent) + Send),
    ) -> Result<ish_models::ModelReply, ish_models::ModelError> {
        on_event(ish_models::ModelEvent::Retry {
            attempt: 1,
            reason: "HTTP 429: the provider asked to wait 120 s".into(),
            status: Some(429),
            delay_ms: 120_000,
            usage: None,
        });
        let answer = reply(Some("after the wait"), vec![]);
        Ok(ish_models::ModelReply::from_response(answer))
    }
}

/// Input whose lines come when the test sends them, and that ends when the sender goes.
struct Typing(Receiver<&'static str>);

impl Read for Typing {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let Ok(line) = self.0.recv() else {
            return Ok(0);
        };
        into[..line.len()].copy_from_slice(line.as_bytes());
        Ok(line.len())
    }
}

fn long() -> String {
    "a long answer ".repeat(4_000)
}

fn write(path: &str) -> Answer {
    calls("write", json!({"path": path, "content": "agent\n"}))
}

// ----- a prompt, the end of the input, a resume, /clear -----

#[tokio::test]
async fn a_prompt_is_answered_and_the_session_goes_on_after_a_restart() {
    let folder = Folder::new("resume");
    let model = Model::new(vec![says("the first answer")]);
    let seen = folder
        .typed(&["--mode", "ask"], model, "first\n/history\n")
        .await;
    assert_eq!(seen.left, Ok(false), "the input ended");
    assert!(
        seen.answers.contains("the first answer\n"),
        "{}",
        seen.answers
    );
    assert!(seen.answers.contains(" user: first\n"), "{}", seen.answers);
    let stored = folder.stored().await;
    assert_eq!(stored.len(), 1);
    let how = format!("ish code --resume {}", stored[0]);
    assert!(seen.notes.contains(&how), "{}", seen.notes);

    let model = Model::new(vec![]);
    let flags = ["--resume", &stored[0]];
    let seen = folder
        .typed(&flags, model.clone(), "/status\nsecond\n")
        .await;
    assert!(seen.answers.contains("Mode: ask\n"), "{}", seen.answers);
    let last = model.last();
    assert!(last.contains("first\nthe first answer"), "{last}");
    assert!(last.ends_with("second"), "{last}");
    assert_eq!(folder.stored().await, stored);

    let unknown = folder
        .typed(&["--resume", "nope"], Model::new(vec![]), "x\n")
        .await;
    assert!(unknown.left.unwrap_err().contains("nope"));
}

#[tokio::test]
async fn a_wait_before_a_retry_is_told() {
    let folder = Folder::new("wait");
    let input = Cursor::new(b"go\n".to_vec());
    let seen = folder
        .terminal(&[], Arc::new(Waits), input, &Interrupts::default())
        .await;
    let told = "ish code: HTTP 429: the provider asked to wait 120 s; trying again in 120 s\n";
    assert!(seen.notes.contains(told), "{}", seen.notes);
}

#[cfg(unix)]
impl Folder {
    /// A hook that writes down each start of a session.
    fn hook_starts(&self) {
        let starts = format!("echo start >> '{}'", self.0.join("starts").display());
        self.settings(json!({"sandbox": "off", "hooks": [
            {"id": "starts", "event": "session_start", "command": ["sh", "-c", starts]},
        ]}));
    }

    fn starts(&self) -> usize {
        let starts = std::fs::read_to_string(self.0.join("starts"));
        starts.map_or(0, |text| text.lines().count())
    }
}

/// What the terminal answers itself needs no session: none is stored, so none has to be deleted, and no hook runs.
#[cfg(unix)]
#[tokio::test]
async fn a_terminal_left_without_a_prompt_has_started_no_session() {
    for lines in ["", "/help\n/model\n/history\n/clear\n/history\n"] {
        let folder = Folder::new("empty");
        folder.hook_starts();
        let seen = folder.typed(&[], Model::new(vec![]), lines).await;
        assert_eq!(seen.left, Ok(false));
        assert!(!seen.notes.contains("--resume"), "{}", seen.notes);
        // (what the settings say is told before there is a session)
        assert_eq!(seen.notes.matches("sandbox: off: ").count(), 1);
        assert_eq!(seen.answers.contains("/undo"), !lines.is_empty());
        assert_eq!(seen.answers.contains("Current model: "), !lines.is_empty());
        assert!(folder.stored().await.is_empty());
        assert_eq!(folder.starts(), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_first_prompt_or_command_that_needs_one_starts_the_session_which_is_kept() {
    for lines in ["/status\n", "hello\n", "/status\nhello\n/status\n"] {
        let folder = Folder::new("first");
        folder.hook_starts();
        let seen = folder.typed(&[], Model::new(vec![]), lines).await;
        let [id] = &folder.stored().await[..] else {
            panic!("{lines:?}: one session is kept")
        };
        let how = format!("ish code --resume {id}");
        assert!(seen.notes.contains(&how), "{}", seen.notes);
        assert_eq!(folder.starts(), 1, "{lines:?}");
    }
}

/// ish deletes no session in which a turn ran, whatever is left of its conversation.
#[tokio::test]
async fn a_session_whose_turns_were_undone_is_kept() {
    let folder = Folder::new("undone");
    let model = Model::new(vec![write("made.txt")]);
    let seen = folder.typed(&[], model, "first\n/undo\n/history\n").await;
    assert!(!folder.workspace().join("made.txt").exists());
    assert!(!seen.answers.contains(" user: "), "{}", seen.answers);
    let [id] = &folder.stored().await[..] else {
        panic!("the session is kept")
    };
    let how = format!("ish code --resume {id}");
    assert!(seen.notes.contains(&how), "{}", seen.notes);

    // a command that runs as a turn counts too
    let folder = Folder::new("command-only");
    folder.typed(&[], Model::new(vec![]), "/status\n").await;
    assert_eq!(folder.stored().await.len(), 1);
}

#[tokio::test]
async fn clear_starts_a_new_conversation_and_keeps_the_old_one_stored() {
    let folder = Folder::new("clear");
    let model = Model::new(vec![]);
    let flags = ["--mode", "readonly"];
    let lines = "first\n/clear\nsecond\n/status\n";
    let seen = folder.typed(&flags, model.clone(), lines).await;
    assert!(seen.answers.contains("Conversation history cleared.\n"));
    assert!(
        seen.answers.contains("Mode: readonly\n"),
        "{}",
        seen.answers
    );
    let last = model.texts().pop().unwrap();
    assert!(last.ends_with(&["second".into()]) && !last.contains(&"first".into()));
    assert_eq!(folder.stored().await.len(), 2);
}

#[tokio::test]
async fn a_failed_turn_says_so_and_undo_takes_it_out_of_the_conversation() {
    let made = Folder::new("failed-undone");
    let model = Model::new(vec![
        write("made.txt"),
        Box::new(|| Some(Err("Model API error (400): refused".into()))),
    ]);
    let seen = made
        .typed(&["--mode", "auto"], model.clone(), "first\n/undo\nsecond\n")
        .await;
    assert_eq!(seen.left, Ok(false));
    assert!(!made.workspace().join("made.txt").exists());
    let last = model.texts().pop().unwrap();
    assert!(last.ends_with(&["second".into()]) && !last.contains(&"first".into()));

    let folder = Folder::new("failed");
    let model = Model::new(vec![Box::new(|| {
        Some(Err("Model API error (400): refused".into()))
    })]);
    let seen = folder.typed(&[], model, "first\n").await;
    assert!(
        seen.notes.contains("ish code: the turn failed: "),
        "{}",
        seen.notes
    );
    assert!(seen.notes.contains("refused"), "{}", seen.notes);
}

// ----- flags and the settings file -----

#[tokio::test]
async fn the_mode_of_the_settings_file_holds_unless_one_is_given() {
    let status = "/status\n/clear\n/status\n";
    for (flags, mode) in [
        (&[][..], "Mode: ask\n"),
        (&["--mode", "readonly"], "Mode: readonly\n"),
        (&["--mode", "auto"], "Mode: auto\n"),
    ] {
        let folder = Folder::new("default-mode");
        folder.settings(json!({"default_mode": "ask"}));
        let seen = folder.typed(flags, Model::new(vec![]), status).await;
        // `/clear` goes on in the mode it had
        let said = seen.answers.matches(mode).count();
        assert_eq!(said, 2, "{flags:?}: {}", seen.answers);
    }
}

/// The sandbox the log of the one stored session says last.
async fn sandbox_in_force(folder: &Folder) -> Value {
    let [id] = &folder.stored().await[..] else {
        panic!("one session")
    };
    let store = open_store(&folder.options(&[]), &|_| None).unwrap();
    let events = store.events_after(id, 0, 1000).unwrap();
    let mut said = events.into_iter().filter(|e| e.kind == kind::SANDBOX_STATE);
    said.next_back().unwrap().payload["mode"].clone()
}

#[tokio::test]
async fn a_given_sandbox_counts_before_the_settings_file_and_what_is_said_is_in_force() {
    for (flag, file, holds) in [
        (Some("workspace"), "off", "workspace"),
        (Some("off"), "workspace", "off"),
        (None, "off", "off"),
        (None, "workspace_network", "workspace_network"),
    ] {
        let folder = Folder::new("sandbox");
        folder.settings(json!({"sandbox": file}));
        let flags: Vec<&str> = flag.iter().flat_map(|mode| ["--sandbox", mode]).collect();
        let seen = folder.typed(&flags, Model::new(vec![]), "go\n").await;
        assert_eq!(sandbox_in_force(&folder).await, holds, "{flag:?} {file}");
        let confines = ish_caps::confine::status().files;
        let said = match holds {
            "off" => "ish code: sandbox: off: ".to_string(),
            _ if !confines => "ish code: warning: sandbox: not_enforced: ".to_string(),
            mode => format!("ish code: sandbox: {mode}: "),
        };
        let lines = seen.notes.lines().filter(|line| line.contains("sandbox: "));
        let lines: Vec<&str> = lines.collect();
        assert!(
            lines.len() == 1 && lines[0].starts_with(&said),
            "{flag:?} {file}: {lines:?}"
        );
    }
}

// ----- what a turn asks -----

#[tokio::test]
async fn a_change_waits_for_a_yes() {
    for (answer, written) in [("y\n", true), ("n\n", false), ("\n", false), ("", false)] {
        let folder = Folder::new("permission");
        let model = Model::new(vec![write("made.txt")]);
        let lines = format!("go\n{answer}");
        let seen = folder
            .typed(&["--mode", "ask"], model.clone(), &lines)
            .await;
        assert!(
            seen.notes
                .contains("Approval required for write:\n--- /dev/null (a new file)")
                && seen.notes.contains("+agent")
                && seen.notes.contains("Proceed? [y/N] "),
            "{}",
            seen.notes
        );
        let made = folder.workspace().join("made.txt").exists();
        assert_eq!(made, written, "{answer:?}");
        // Refused or not, the turn goes on to its end.
        assert_eq!(model.texts().len(), 2, "{answer:?}");
    }
}

/// An isolated session writes outside its folder: the approval shows what that file holds.
#[tokio::test]
async fn a_change_is_shown_as_the_sessions_sandbox_sees_it() {
    let folder = Folder::new("preview");
    let outside = folder.0.join("outside.txt");
    std::fs::write(&outside, "what it held\n").unwrap();
    let model = Model::new(vec![write(outside.to_str().unwrap())]);
    let flags = ["--mode", "ask", "--isolated=force"];
    let seen = folder.typed(&flags, model, "go\nn\n").await;
    assert!(seen.notes.contains("-what it held"), "{}", seen.notes);
}

#[test]
fn an_option_that_lasts_is_chosen_by_its_number_and_anything_else_is_a_no() {
    let option = |id: &str| json!({"option_id": id, "name": id, "kind": id});
    let options = [
        "allow_once",
        "allow_session",
        "reject_once",
        "reject_session",
    ]
    .map(option);
    let ask: PermissionAsk = serde_json::from_value(json!({
        "tool": "bash", "kind": "execute", "title": "ls", "arguments": {}, "locations": [],
        "options": options
    }))
    .unwrap();
    for (typed, chosen) in [
        ("y", "allow_once"),
        ("YES", "allow_once"),
        ("1", "allow_session"),
        ("2", "reject_session"),
        ("0", "reject_once"),
        ("3", "reject_once"),
        ("sure", "reject_once"),
        ("", "reject_once"),
    ] {
        assert_eq!(permission_option(typed, &ask), chosen, "{typed:?}");
    }
}

#[tokio::test]
async fn a_question_is_answered_by_number_in_words_or_not_at_all() {
    let question = json!({"question": "Which\u{1b}[2J colour?", "allow_text": true,
                          "options": [{"label": "red"}, {"label": "blue"}]});
    for (answer, expected) in [("2\n", "blue"), ("green\n", "green"), ("", "")] {
        let folder = Folder::new("question");
        let model = Model::new(vec![calls("ask_user", question.clone())]);
        let lines = format!("go\n{answer}");
        let seen = folder.typed(&[], model.clone(), &lines).await;
        assert!(
            seen.notes.contains("  1. red\n  2. blue\n"),
            "{}",
            seen.notes
        );
        assert!(!seen.notes.contains('\u{1b}'), "{}", seen.notes);
        let result = model.texts().pop().unwrap().pop().unwrap();
        assert!(result.contains(expected), "{answer:?}: {result}");
        assert!(!result.contains("red"), "{answer:?}: {result}");
        assert_eq!(model.texts().len(), 2);
    }
}

/// An answer that is not taken is said to be so, and the turn does not wait for another.
#[tokio::test]
async fn an_answer_that_is_too_long_declines_the_question() {
    let folder = Folder::new("long-answer");
    let question = json!({"question": "Which colour?"});
    let model = Model::new(vec![calls("ask_user", question)]);
    let lines = format!("go\n{}\n", "green ".repeat(20_000));
    let seen = folder.typed(&[], model.clone(), &lines).await;
    assert!(
        seen.notes.contains("ish code: the answer is longer"),
        "{}",
        seen.notes
    );
    assert_eq!(model.texts().len(), 2);
    assert!(!model.last().contains("green"));
}

#[tokio::test]
async fn a_plan_is_changed_then_approved_and_carried_out() {
    let folder = Folder::new("plan");
    let presents = || calls("present_plan", json!({"plan": "1. write made.txt"}));
    let model = Model::new(vec![
        write("too-early.txt"),
        presents(),
        presents(),
        write("made.txt"),
    ]);
    let lines = "go\nname the file first\n2\n/status\n/plan\n";
    let seen = folder
        .typed(&["--mode", "plan"], model.clone(), lines)
        .await;
    assert!(
        seen.notes.contains("Plan 1:\n1. write made.txt\n"),
        "{}",
        seen.notes
    );
    assert!(seen.notes.contains("Plan 2:\n"), "{}", seen.notes);
    assert!(model.last().contains("name the file first"));
    assert!(!folder.workspace().join("too-early.txt").exists());
    assert!(
        folder.workspace().join("made.txt").exists(),
        "{}",
        seen.notes
    );
    assert!(seen.answers.contains("Mode: auto\n"), "{}", seen.answers);
    assert!(
        seen.answers.contains("Plan 2 (approved):"),
        "{}",
        seen.answers
    );

    // Without an answer nothing is approved.
    let folder = Folder::new("plan-rejected");
    let model = Model::new(vec![presents(), write("made.txt")]);
    let seen = folder
        .typed(&["--mode", "plan"], model.clone(), "go\n")
        .await;
    assert_eq!(seen.left, Ok(false));
    assert_eq!(model.texts().len(), 1);
    assert!(!folder.workspace().join("made.txt").exists());
}

// ----- Ctrl-C -----

/// Ctrl-C while a permission is asked cancels the turn; what is typed next is a prompt.
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_at_a_question_cancels_the_turn_and_the_next_line_is_a_prompt() {
    let folder = Folder::new("ctrl-c");
    let interrupts = Interrupts::default();
    let model = Model::new(vec![write("made.txt")]);
    let (keys, input) = channel();
    keys.send("go\n").unwrap();
    let notes = Written::default();
    let person = std::thread::spawn({
        let (interrupts, notes) = (interrupts.clone(), notes.clone());
        move || {
            // until the question is open (the assertion below fails if it never is)
            let since = std::time::Instant::now();
            while !notes.text().contains("Proceed? [y/N]")
                && since.elapsed() < std::time::Duration::from_secs(50)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let pressed = interrupts.interrupt();
            keys.send("y\n").unwrap();
            pressed
        }
    });
    let input = BufReader::new(Typing(input));
    let flags = ["--mode", "ask"];
    let seen = folder
        .terminal_noting(&flags, model.clone(), input, &interrupts, notes)
        .await;
    assert_eq!(person.join().unwrap(), Pressed::Cancelled);
    assert_eq!(seen.left, Ok(false));
    assert!(seen.notes.contains("Proceed? [y/N]"), "{}", seen.notes);
    assert!(!folder.workspace().join("made.txt").exists());
    assert_eq!(model.texts().len(), 2);
    assert!(model.last().ends_with("\ny"), "{}", model.last());
    // The request was withdrawn, not answered with a no.
    let store = open_store(&folder.options(&[]), &|_| None).unwrap();
    let id = folder.stored().await.remove(0);
    let events = store.events_after(&id, 0, 1_000).unwrap();
    let mut events = events.iter();
    let resolved = events.find(|event| event.kind == kind::PERMISSION_RESOLVED);
    assert_eq!(resolved.unwrap().payload["outcome"], "cancelled");
}

/// Input that says when it is read.
struct Told(Typing, std::sync::mpsc::Sender<()>);

impl Read for Told {
    fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> {
        let _ = self.1.send(());
        self.0.read(to)
    }
}

#[tokio::test]
async fn a_question_nobody_waits_for_any_more_reads_no_line_ahead() {
    let (keys, input) = channel();
    let (told, reads) = channel();
    let mut lines = Lines::of(BufReader::new(Told(Typing(input), told)));
    let wait = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(wait, lines.next()).await.is_err());
    keys.send("one\n").unwrap();
    assert_eq!(lines.next().await, Ok(Some("one\n".into())));
    reads.recv().unwrap();
    assert!(reads.recv_timeout(wait).is_err());
}

#[tokio::test]
async fn a_failed_or_cancelled_compaction_leaves_the_conversation_as_it_was() {
    let folder = Folder::new("failed-compact");
    let interrupts = Interrupts::default();
    let pressed = interrupts.clone();
    let model = Model::new(vec![
        says(long()),
        says("two"),
        Box::new(|| Some(Err("Model API error (400): refused".into()))),
        Box::new(move || {
            assert_eq!(pressed.interrupt(), Pressed::Cancelled);
            None
        }),
    ]);
    let input = Cursor::new(b"first\nsecond\n/compact\n/compact\nthird\n".to_vec());
    let seen = folder
        .terminal(&[], model.clone(), input, &interrupts)
        .await;
    let failed = "Not compacted, the conversation is as it was: ";
    assert!(seen.answers.contains(failed), "{}", seen.answers);
    assert!(seen.answers.contains("refused"));
    let last = model.last();
    assert!(last.contains(&long()) && last.ends_with("second\ntwo\nthird"));
    // Nothing runs any more: the next Ctrl-C ends the session.
    assert_eq!(interrupts.interrupt(), Pressed::Leave);
}

// ----- the trust of the folder's settings -----

#[tokio::test]
async fn a_person_is_asked_once_whether_the_folders_settings_are_trusted() {
    let mut folder = Folder::new("trust");
    folder.1 = true;
    folder.add_settings("src");
    let model = Model::new(vec![]);
    let seen = folder.typed(&[], model.clone(), "\nhello\nagain\n").await;
    assert!(
        seen.notes.contains("allows without asking: "),
        "{}",
        seen.notes
    );
    assert_eq!(seen.notes.matches("Trust it? [y/N]").count(), 1);
    assert_eq!(model.texts().len(), 2, "the answer is no prompt");
    assert_eq!(folder.trust(), TrustState::Declined);
    // the no is remembered for these settings, and only for them
    let seen = folder.typed(&[], Model::new(vec![]), "hello\n").await;
    assert!(!seen.notes.contains("Trust it?"), "{}", seen.notes);

    folder.add_settings("docs");
    let seen = folder.typed(&[], Model::new(vec![]), "y\n/status\n").await;
    assert!(seen.answers.contains(": trusted\n"), "{}", seen.answers);
    assert_eq!(folder.trust(), TrustState::Trusted);
}

#[tokio::test]
async fn without_a_person_or_an_answer_nothing_is_trusted() {
    let mut folder = Folder::new("no-trust");
    folder.add_settings("src");
    let model = Model::new(vec![]);
    let seen = folder.typed(&[], model.clone(), "yes\n").await;
    assert!(seen.notes.contains("is not trusted"), "{}", seen.notes);
    assert!(!seen.notes.contains("Trust it?"), "{}", seen.notes);
    assert!(model.last().ends_with("yes"), "the line is a prompt");
    assert_eq!(folder.trust(), TrustState::Untrusted);

    folder.1 = true;
    let seen = folder.typed(&[], Model::new(vec![]), "").await;
    assert!(seen.notes.contains("Trust it?"), "{}", seen.notes);
    assert_eq!(folder.trust(), TrustState::Untrusted);
}

// ----- the commands -----

/// A skill of the workspace that is left out is named to the person once, with why.
#[cfg(unix)]
#[tokio::test]
async fn a_skill_that_is_left_out_is_said_once() {
    let folder = Folder::new("skill-left-out");
    folder.add_skill("review");
    let outside = folder.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "text").unwrap();
    let link = folder.workspace().join(".agents/skills/far");
    std::os::unix::fs::symlink(&outside, link).unwrap();
    let model = Model::new(vec![]);
    let seen = folder.typed(&[], model, "one\ntwo\n/exit\n").await;
    let said = seen
        .notes
        .matches(".agents/skills/far/SKILL.md' is not loaded: it leads out of");
    assert_eq!(said.count(), 1, "{}", seen.notes);
}

#[tokio::test]
async fn only_text_and_skills_reach_the_model() {
    let folder = Folder::new("loop");
    folder.add_skill("review");
    let model = Model::new(vec![]);
    let seen = folder
        .typed(
            &[],
            model.clone(),
            "/help\n/status\n/plan\n/context\n/skills\n/undo\n/compact\n/model\n/model x\n/history\n\
             /clear\n/status now\n/unknown word\n/usr/bin/env is a path\n/review the diff\n/exit\n\
             never read\n",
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

    let workspace = folder.workspace().canonicalize().unwrap();
    for expected in [
        "/exit: ".to_string(),
        "/review [what to do with the skill]: Does review\n".into(),
        format!("Workspace: {}\nMode: auto\n", workspace.display()),
        "Messages: 0\nBackground jobs: 0\nWaiting messages: 0\nCost: $0.0000\n".into(),
        "No plan yet.\n".into(),
        "mode: \"auto\"\n".into(),
        "review: Does review\n".into(),
        "Nothing to undo.\n".into(),
        "Current model: ".into(),
        "invalid value for option 'model'. Choose from: ".into(),
        "/status takes nothing".into(),
    ] {
        assert!(
            seen.answers.contains(&expected),
            "{expected}: {}",
            seen.answers
        );
    }
}

#[tokio::test]
async fn the_model_command_switches_the_model_of_the_next_turn_and_of_a_new_conversation() {
    let folder = Folder::new("model");
    // Choosing a model is not yet a conversation: nothing is stored.
    let seen = folder
        .typed(&["--models", "other"], Model::new(vec![]), "/model other\n")
        .await;
    assert!(
        seen.answers.contains("Model of the next turn: other\n"),
        "{}",
        seen.answers
    );
    assert_eq!(folder.stored().await, Vec::<String>::new());

    let lines = "/model other\n/model\nfirst\n/model\n/clear\n/model\n/clear\n";
    let seen = folder
        .typed(&["--models", "other"], Model::new(vec![says("one")]), lines)
        .await;
    let current = seen.answers.matches("Current model: other\n").count();
    assert_eq!(current, 3, "{}", seen.answers);
    // Only the conversation that was prompted is stored, not the ones `/clear` left empty.
    assert_eq!(folder.stored().await.len(), 1);

    // The session of a conversation after `/clear` gets the chosen model when it starts.
    let lines = "first\n/model other\n/clear\nsecond\n/model\n";
    let answers = Model::new(vec![says("one"), says("two")]);
    let seen = folder.typed(&["--models", "other"], answers, lines).await;
    let current = seen.answers.matches("Current model: other\n").count();
    assert_eq!(current, 1, "{}", seen.answers);
}

#[tokio::test]
async fn compact_asks_the_model_for_a_summary_and_the_next_turn_goes_on_from_it() {
    let folder = Folder::new("compact");
    let model = Model::new(vec![says(long()), says("two"), says("THE SUMMARY")]);
    let lines = "first\nsecond\n/compact keep every file name\nthird\n";
    let seen = folder.typed(&[], model.clone(), lines).await;
    let said = "Compacted the conversation: ";
    assert!(seen.answers.contains(said), "{}", seen.answers);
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
}

/// As `ish code` itself starts it.
#[tokio::test]
async fn the_command_runs_the_session_over_its_own_store() {
    let folder = Folder::new("whole");
    let model = Model::new(vec![]);
    let options = folder.options(&[]);
    let input = Cursor::new(b"first\n".to_vec());
    let status = crate::cli::run_with_model(options, Some(model), input, env()).await;
    assert_eq!(status, 0);
    assert_eq!(folder.stored().await.len(), 1);
    // Without a key it does not start.
    let input = Cursor::new(b"first\n".to_vec());
    let nothing: EnvFn = Arc::new(|_| None);
    let status = crate::cli::run_with_model(folder.options(&[]), None, input, nothing).await;
    assert_eq!(status, 2);
    assert_eq!(folder.stored().await.len(), 1);
}

#[tokio::test]
async fn undo_after_a_compaction_brings_back_the_conversation_before_the_turn() {
    let folder = Folder::new("undo-compacted");
    let model = Model::new(vec![says(long()), says("two"), says("THE SUMMARY")]);
    let lines = "first\nsecond\n/compact\n/undo\nthird\n";
    let seen = folder
        .typed(&["--mode", "auto"], model.clone(), lines)
        .await;
    assert_eq!(seen.left, Ok(false));
    let last = model.texts().pop().unwrap();
    assert!(last.iter().any(|text| text == "first"), "{}", last.len());
    assert!(!last
        .iter()
        .any(|text| text == "second" || text.contains("THE SUMMARY")));
}

// ----- /undo restores the session's checkpoints -----

fn edit(path: &str, old: &str, new: &str) -> Answer {
    let edits = json!([{"old_string": old, "new_string": new}]);
    calls("edit", json!({"path": path, "edits": edits}))
}

fn bash(command: &str) -> Answer {
    calls("bash", json!({"command": command}))
}

impl Folder {
    fn put(&self, name: &str, content: &str) {
        std::fs::write(self.workspace().join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.workspace().join(name)).ok()
    }
}

/// An edit that was approved is taken back; the repository's own refs and index are left alone.
#[tokio::test]
async fn undo_takes_back_an_edit_and_leaves_the_repository_alone() {
    let folder = Folder::new("undo-edit");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(folder.workspace())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    folder.put("a.txt", "one\n");
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "initial"]);
    let before = (git(&["for-each-ref"]), git(&["diff", "--cached"]));
    let model = Model::new(vec![edit("a.txt", "one", "two"), says("edited")]);
    let seen = folder
        .typed(&["--mode", "ask"], model, "change it\ny\n/undo\n")
        .await;
    assert!(seen.answers.contains("Went back"), "{}", seen.answers);
    assert_eq!(folder.read("a.txt").unwrap(), "one\n");
    assert_eq!((git(&["for-each-ref"]), git(&["diff", "--cached"])), before);
}

#[tokio::test]
async fn undo_takes_back_what_a_command_changed() {
    let folder = Folder::new("undo-command");
    folder.put("changed.txt", "one\n");
    folder.put("deleted.txt", "kept\n");
    let command = "echo two > changed.txt && rm deleted.txt && echo new > made.txt";
    let model = Model::new(vec![bash(command), says("ran")]);
    let seen = folder
        .typed(&["--mode", "auto"], model, "run it\n/undo\n")
        .await;
    assert!(seen.answers.contains("Went back"), "{}", seen.answers);
    assert_eq!(folder.read("changed.txt").unwrap(), "one\n");
    assert_eq!(folder.read("deleted.txt").unwrap(), "kept\n");
    // a file that is new since a command may not be the command's: it stays, and is named
    assert_eq!(folder.read("made.txt").unwrap(), "new\n");
    let left = seen.answers.lines().find(|line| line.contains("made.txt"));
    assert!(left.unwrap().contains("(uncertain)"), "{}", seen.answers);
}

#[tokio::test]
async fn undo_twice_takes_back_two_turns_and_then_there_is_nothing() {
    let folder = Folder::new("undo-twice");
    let model = Model::new(vec![
        write("first.txt"),
        says("one"),
        write("second.txt"),
        says("two"),
    ]);
    let lines = "first\nsecond\n/undo\n/undo\n/undo\n";
    let seen = folder.typed(&["--mode", "auto"], model, lines).await;
    assert_eq!(folder.read("first.txt"), None, "{}", seen.answers);
    assert_eq!(folder.read("second.txt"), None, "{}", seen.answers);
    assert!(
        seen.answers.contains("Nothing to undo."),
        "{}",
        seen.answers
    );
}

#[tokio::test]
async fn undo_works_after_a_restart() {
    let folder = Folder::new("undo-restart");
    let model = Model::new(vec![write("made.txt"), says("made")]);
    folder.typed(&["--mode", "auto"], model, "make it\n").await;
    assert!(folder.read("made.txt").is_some());
    let stored = folder.stored().await;
    let flags = ["--resume", &stored[0]];
    let seen = folder.typed(&flags, Model::new(vec![]), "/undo\n").await;
    assert!(seen.answers.contains("Went back"), "{}", seen.answers);
    assert_eq!(folder.read("made.txt"), None);
}

#[tokio::test]
async fn undo_works_outside_a_git_repository() {
    let folder = Folder::new("undo-no-git");
    assert!(!folder.workspace().join(".git").exists());
    folder.put("a.txt", "one\n");
    let model = Model::new(vec![write("a.txt"), says("written")]);
    let seen = folder
        .typed(&["--mode", "auto"], model, "write it\n/undo\n")
        .await;
    assert!(seen.answers.contains("Restored"), "{}", seen.answers);
    assert_eq!(folder.read("a.txt").unwrap(), "one\n");
    assert!(!folder.workspace().join(".git").exists());
}

#[tokio::test]
async fn a_mentioned_file_goes_to_the_model_with_the_prompt() {
    let folder = Folder::new("mention");
    std::fs::write(folder.workspace().join("notes.txt"), "a local note").unwrap();
    let model = Model::new(vec![]);
    folder.typed(&[], model.clone(), "read @notes.txt\n").await;
    assert!(model.last().contains("a local note"), "{}", model.last());
}

#[test]
fn a_skill_of_the_folder_is_a_command_unless_a_built_in_has_its_name() {
    let folder = Folder::new("skills");
    for name in ["review", "undo", "help"] {
        folder.add_skill(name);
    }
    let commands = crate::commands::FolderCommands {
        context: Default::default(),
        skills: ish_engine::session::features::workspace_skills(&folder.workspace()),
    };
    let offered = advertised(&commands);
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

#[test]
fn only_a_session_takes_the_plan_mode_and_only_the_terminal_goes_on_with_one() {
    let parse = |words: &[&str]| parse_options_from(words.iter().map(|word| word.to_string()));
    assert_eq!(parse(&["--mode", "plan"]).unwrap().mode, "plan");
    assert!(parse(&["serve-acp", "--mode", "plan"]).is_ok());
    assert!(parse(&["run", "x", "--mode", "plan"]).is_err());
    assert!(parse(&["serve-mcp", "--mode", "plan"]).is_err());
    assert!(parse(&["run", "x", "--resume", "id"]).is_err());
}

/// The effort values `ish code` offers are those of the model its `--provider-api` calls, and an effort chosen for
/// the model before still runs a turn: the model layer sends it as the nearest one the new model takes.
#[tokio::test]
async fn the_effort_values_follow_the_model_and_a_kept_effort_still_runs() {
    let folder = Folder::new("effort");
    let flags = ["--model", "claude-opus-4-8", "--models", "claude-haiku-4-5"];
    let all = json!(["default", "none", "low", "medium", "high", "xhigh", "max"]);
    // `max` is sent to it as `high` is, so it is not offered
    let of_haiku = json!(["default", "none", "low", "medium", "high"]);
    for (api, of_the_other) in [(Some("anthropic"), of_haiku), (None, Value::Null)] {
        let api: Vec<&str> = api
            .into_iter()
            .flat_map(|api| ["--provider-api", api])
            .collect();
        let options = folder.options(&[&flags[..], &api].concat());
        let store = SessionStore::open_in_memory().unwrap();
        let model = Model::new(vec![says("done")]);
        let host = host(&options, env(), store, Some(model), None).unwrap();
        let session = host.start_session(Default::default()).await.unwrap();
        let efforts = || {
            let effort = session.config().into_iter().find(|o| o.key == "effort");
            json!(effort.unwrap().allowed_values)
        };
        let before = efforts();
        session.set_config("effort", json!("max")).unwrap();
        session
            .set_config("model", json!("claude-haiku-4-5"))
            .unwrap();
        match of_the_other {
            // Chat Completions takes every word, whatever the model is named.
            Value::Null => assert_eq!(efforts(), before),
            of_the_other => {
                assert_eq!(before, all);
                assert_eq!(efforts(), of_the_other);
                for effort in ["xhigh", "max"] {
                    assert!(session.set_config("effort", json!(effort)).is_err());
                }
            }
        }
        let parts = vec![ContentPart::Text { text: "go".into() }];
        let ended = session.prompt(parts).await.unwrap().finish().await.unwrap();
        assert_eq!(ended.payload["stop_reason"], "end_turn", "{ended:?}");
    }
}

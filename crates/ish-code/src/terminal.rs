//! The terminal session of `ish code`: a client of a session host in this process. The session, its
//! store, its commands and what it asks are the ones every client gets; here is only what a person
//! types and reads, and the commands that are about the terminal itself.

use crate::acp::{self, EnvFn};
use crate::agent::{approval_preview, collapsed_blanks, expand_mentions, visible, visible_lines};
use crate::cli::{failed_turn, kept_outputs, retry_note, Interrupts, Options, Pressed};
use crate::config::RunSettings;
use crate::trust;
use ish_data_plane::events::{
    kind, ContentPart, CoreEvent, Mode, PermissionAsk, PermissionOption, PlanAnswer, PlanDecision,
    PlanOptionId, PlanPresented, QuestionAnswer, QuestionRequested, SandboxMode, SandboxState,
    SessionOptions, SettingsChange, TrustDecision, TrustState, UiError,
};
use ish_data_plane::types::ChatMessage;
use ish_engine::session::commands::{
    help_text, parse_terminal, terminal_commands, BuiltIn, Command, Terminal, TerminalCall,
    WorkspaceCommands,
};
use ish_engine::session::{LoadOptions, Session, SessionFiles, SessionHost, TurnHandle};
use std::collections::HashSet;
use std::io::{BufRead, IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// What sets the sandbox of a terminal session.
const SANDBOX_SETTINGS: &str =
    "`--sandbox`, `ISH_SANDBOX` or `sandbox` in a settings file (workspace_network or off)";

/// What the agents of a terminal session's turns share.
#[derive(Clone, Default)]
pub(crate) struct Shared {
    /// What Ctrl-C acts on.
    pub(crate) interrupts: Interrupts,
    /// Where `--db` keeps the stored tool outputs.
    pub(crate) output_dir: Option<PathBuf>,
    /// Where the commands run when that is a container, as its own line says it.
    pub(crate) container: Arc<std::sync::OnceLock<String>>,
}

/// Where the session writes: the answers, and beside them what is asked and warned about.
pub(crate) struct Screen {
    pub(crate) answers: Box<dyn Write + Send>,
    pub(crate) notes: Box<dyn Write + Send>,
    /// A person types the input: only then is something asked that no turn of theirs asks.
    pub(crate) person: bool,
}

impl Screen {
    pub(crate) fn standard() -> Self {
        Self {
            answers: Box::new(std::io::stdout()),
            notes: Box::new(std::io::stderr()),
            person: std::io::stdin().is_terminal(),
        }
    }

    // (A closed output ends nothing, as for a run.)
    fn say(&mut self, text: &str) {
        let _ = writeln!(self.answers, "{text}");
    }

    fn piece(&mut self, text: &str) {
        let _ = write!(self.answers, "{text}");
        let _ = self.answers.flush();
    }

    fn note(&mut self, text: &str) {
        let _ = writeln!(self.notes, "{text}");
    }

    fn ask(&mut self, text: &str) {
        let _ = write!(self.notes, "{text} ");
        let _ = self.notes.flush();
    }
}

/// The interactive session on this process's terminal, `input` in place of its input.
/// `Ok(true)`: Ctrl-C ended it.
pub(crate) async fn interactive(
    options: &Options,
    model: Option<Arc<dyn ish_models::ModelBackend>>,
    env: EnvFn,
    input: impl BufRead + Send + 'static,
) -> Result<bool, String> {
    // A key that is missing is said now, not at the first prompt.
    let settings = RunSettings::resolve(&options.flags, &*env, Path::new("/"), true)?;
    let shared = Shared {
        output_dir: kept_outputs(options),
        ..Shared::default()
    };
    let store = acp::open_store(options)?;
    let host = acp::host(options, env, store, model, Some(shared.clone()))?;
    let watcher = spawn_interrupt_watcher(shared.interrupts.clone());
    let screen = Screen::standard();
    let left = run(options, &settings.model, &host, &shared, input, screen).await;
    acp::close(&host, acp::CLOSE_DEADLINE).await;
    watcher.abort();
    left
}

/// Runs a terminal session of `host` until its input ends. `Ok(true)`: Ctrl-C ended it.
pub(crate) async fn run(
    options: &Options,
    model: &str,
    host: &SessionHost,
    shared: &Shared,
    input: impl BufRead + Send + 'static,
    screen: Screen,
) -> Result<bool, String> {
    let session = match &options.resume {
        Some(id) => resumed(host, id).await,
        None => {
            let folder = &options.workspace;
            let folder = std::fs::create_dir_all(folder).and_then(|()| folder.canonicalize());
            let folder = folder.map_err(|error| {
                let folder = options.workspace.display();
                format!("Invalid coding workspace '{folder}': {error}")
            })?;
            // (a mode that was not given leaves the choice to the settings files)
            let mode = options.mode_given.then_some(&*options.mode);
            started(host, &folder, mode).await
        }
    }
    .map_err(|error| error.message)?;
    // Without its container nothing is asked of the model.
    if let SessionFiles::Sandbox(sandbox) = host.factory().files() {
        let owner = ish_caps::jobs::JobOwner {
            id: session.id().to_string(),
            sandbox: None,
            call: Vec::new(),
        };
        let started =
            ish_caps::jobs::with_job_owner(Some(owner), sandbox.tool_bash(":", None, None));
        started
            .await
            .map_err(|error| format!("{}: {error}", ish_caps::backend::SANDBOX_UNAVAILABLE))?;
    }
    let mut terminal = TerminalSession {
        options,
        model,
        host,
        shared,
        session,
        prompted: false,
        lines: Lines::of(input),
        screen,
        asked_trust: HashSet::new(),
    };
    terminal.say_sandbox();
    let left = terminal.run().await;
    terminal.leave().await;
    left
}

fn settings_of_a_person() -> SettingsChange {
    SettingsChange {
        interactive: Some(true),
        commands: Some(true),
        ..SettingsChange::default()
    }
}

/// `mode`: `None` starts it in the mode of the settings files, else in the default one.
async fn started(
    host: &SessionHost,
    folder: &Path,
    mode: Option<&str>,
) -> Result<Arc<Session>, UiError> {
    host.start_session(SessionOptions {
        mode: mode.map(str::to_string),
        cwd: Some(folder.to_string_lossy().into_owned()),
        settings: settings_of_a_person(),
        ..SessionOptions::default()
    })
    .await
}

/// The session goes on in the folder and mode it was in.
async fn resumed(host: &SessionHost, id: &str) -> Result<Arc<Session>, UiError> {
    let options = LoadOptions {
        settings: settings_of_a_person(),
        ..LoadOptions::default()
    };
    Ok(host.load_session_with(id, options).await?.session)
}

struct TerminalSession<'a> {
    options: &'a Options,
    /// The model the terminal was started with.
    model: &'a str,
    host: &'a SessionHost,
    shared: &'a Shared,
    session: Arc<Session>,
    /// A turn was started in the session here, also one of a command.
    prompted: bool,
    lines: Lines,
    screen: Screen,
    /// The folders whose trust was asked about here, with their settings of then.
    asked_trust: HashSet<(String, Option<String>)>,
}

impl TerminalSession<'_> {
    fn folder(&self) -> PathBuf {
        let folder = self.session.cwd().map(PathBuf::from);
        folder.unwrap_or_else(|| self.options.workspace.clone())
    }

    /// What confines the session's commands: what holds for the session, whatever chose it.
    fn sandbox(&self) -> Option<SandboxState> {
        let info = self.host.info(self.session.id()).ok()?;
        Some(info.sandbox)
    }

    fn say_sandbox(&mut self) {
        let Some(state) = self.sandbox() else { return };
        let line = self.shared.container.get().cloned();
        let line = line.or_else(|| acp::sandbox_line(state.mode, SANDBOX_SETTINGS, &state.limits));
        let line = match line {
            Some(line) => line,
            None if state.mode == SandboxMode::Off => {
                "sandbox: off: commands run with this user's rights and network".into()
            }
            None => return,
        };
        self.screen.note(&format!("ish code: {line}"));
    }

    async fn run(&mut self) -> Result<bool, String> {
        let folder = self.folder().display().to_string();
        self.screen
            .say(&format!("ish code · {folder} · /help for commands"));
        loop {
            self.ask_trust().await;
            // Waiting for a line ends on Ctrl-C too, so that the session closes as `/exit` closes it.
            let line = tokio::select! {
                biased;
                () = self.shared.interrupts.leave.cancelled() => return Ok(true),
                line = self.lines.next() => line?,
            };
            let Some(line) = line else {
                return Ok(false);
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some(workspace) = self.session.workspace_commands() else {
                self.prompt(line).await;
                continue;
            };
            match parse_terminal(line, &*workspace) {
                Some(TerminalCall::Terminal { command, arguments }) => {
                    if command == Terminal::Exit {
                        return Ok(false);
                    }
                    self.own_command(command, &arguments, &*workspace).await?;
                }
                Some(TerminalCall::Command(call))
                    // (`/plan` may bring a task, which is read like any prompt.)
                    if matches!(call.command, Command::BuiltIn(command) if command != BuiltIn::Plan) =>
                {
                    let cancel = self.shared.interrupts.begin_turn();
                    self.turn(line.to_string(), &cancel).await;
                    self.shared.interrupts.end_turn();
                }
                _ => self.prompt(line).await,
            }
        }
    }

    /// Between turns: put the settings of a folder that wait for an answer to the person. Each content is asked about
    /// once; nothing but a typed yes trusts it, and without a person it is only said.
    async fn ask_trust(&mut self) {
        // (Settings that cannot be read are the next turn's error.)
        for folder in self.session.trust().await.unwrap_or_default() {
            let about = (folder.path.clone(), folder.content_hash.clone());
            if folder.state != TrustState::Untrusted || !self.asked_trust.insert(about) {
                continue;
            }
            let settings = visible(&folder.settings_path);
            if let Some(why) = &folder.error {
                let why = visible(why);
                self.screen.note(&format!("{settings} is not used: {why}"));
                continue;
            }
            if !self.screen.person {
                self.screen.note(&format!(
                    "{settings} is not trusted: its servers, hooks and permissions are not used. \
                     `ish code trust` shows it and asks you."
                ));
                continue;
            }
            self.screen.note(&format!("{settings} asks for this:"));
            for line in trust::asked(&folder) {
                self.screen.note(&format!("  {line}"));
            }
            self.screen.ask("Trust it? [y/N]");
            // A Ctrl-C, or the end of the input, is no answer: another session asks again.
            let cancel = self.shared.interrupts.begin_turn();
            let typed = self.answer(&cancel).await;
            self.shared.interrupts.end_turn();
            let Some(typed) = typed else { continue };
            let decision = if trust::is_yes(&typed) {
                TrustDecision::Trusted
            } else {
                TrustDecision::Declined
            };
            let answered = self
                .session
                .set_trust(trust::answer(&folder, decision))
                .await;
            if let Err(error) = answered {
                self.screen.note(&format!("ish code: {}", error.message));
            }
        }
    }

    async fn own_command(
        &mut self,
        command: Terminal,
        arguments: &str,
        workspace: &dyn WorkspaceCommands,
    ) -> Result<(), String> {
        match command {
            Terminal::Exit => {}
            Terminal::Help => self.screen.say(&help_text(&terminal_commands(workspace))),
            Terminal::Clear => {
                let mode = self.session.mode();
                let next = started(self.host, &self.folder(), Some(mode.as_str())).await;
                let next = next.map_err(|error| error.message)?;
                let holds = |state: SandboxState| (state.mode, state.limits);
                let before = self.sandbox().map(holds);
                self.leave().await;
                self.session = next;
                self.prompted = false;
                if self.sandbox().map(holds) != before {
                    self.say_sandbox();
                }
                self.screen.say("Conversation history cleared.");
            }
            Terminal::Model if arguments.is_empty() => {
                let config = self.session.config();
                let model = config.iter().find(|option| option.key == "model");
                let model = model.and_then(|option| option.value.as_str());
                let model = model.filter(|model| !model.is_empty());
                let model = model.unwrap_or(self.model);
                self.screen.say(&format!("Current model: {model}"));
            }
            Terminal::Model => self.screen.say(&format!(
                "Model changes apply on restart; use --model {arguments}."
            )),
            Terminal::History => {
                let messages = self.session.history();
                let messages = messages
                    .into_iter()
                    .filter_map(|message| serde_json::from_value::<ChatMessage>(message).ok());
                for (i, message) in messages.enumerate() {
                    let text = match message.text() {
                        text if text.is_empty() => "[tool activity]".to_string(),
                        text => text,
                    };
                    self.screen
                        .say(&format!("{} {}: {text}", i + 1, message.role));
                }
            }
        }
        Ok(())
    }

    /// A turn that asks the model.
    async fn prompt(&mut self, line: &str) {
        // From here a Ctrl-C cancels this turn.
        let cancel = self.shared.interrupts.begin_turn();
        let text = expand_mentions(&self.folder(), line);
        self.turn(text, &cancel).await;
        self.shared.interrupts.end_turn();
    }

    /// One turn, from its prompt to its end.
    async fn turn(&mut self, text: String, cancel: &CancellationToken) {
        let session = self.session.clone();
        let started = session.prompt(vec![ContentPart::Text { text }]);
        tokio::pin!(started);
        let started = tokio::select! {
            biased;
            started = &mut started => started,
            () = cancel.cancelled() => {
                self.session.cancel();
                started.await
            }
        };
        let mut turn = match started {
            Ok(turn) => turn,
            // (Cancelled before it began: nothing of it is there.)
            Err(_) if cancel.is_cancelled() => return,
            Err(error) => return self.failed(&error.message),
        };
        self.prompted = true;
        let mut line_open = false;
        while let Some(event) = self.next_event(&mut turn, cancel).await {
            let data = &event.payload;
            match event.kind.as_str() {
                kind::TOKEN => {
                    let text = data["text"].as_str().unwrap_or_default();
                    self.screen.piece(text);
                    if !text.is_empty() {
                        line_open = !text.ends_with('\n');
                    }
                }
                kind::PERMISSION_REQUESTED | kind::QUESTION_REQUESTED | kind::PLAN_PRESENTED => {
                    if std::mem::take(&mut line_open) {
                        self.screen.say("");
                    }
                    self.request(&event, cancel).await;
                }
                kind::STREAM_RETRY => {
                    if let Some(note) = retry_note(&event.kind, data) {
                        if std::mem::take(&mut line_open) {
                            self.screen.say("");
                        }
                        self.screen.note(&note);
                    }
                }
                kind::TURN_END => {
                    if std::mem::take(&mut line_open) {
                        self.screen.say("");
                    }
                    if let Some(error) = data["message"].as_str() {
                        self.failed(error);
                    }
                }
                _ => {}
            }
        }
    }

    /// The turn's next event; a Ctrl-C meanwhile cancels the turn, which then ends as any does.
    async fn next_event(
        &self,
        turn: &mut TurnHandle,
        cancel: &CancellationToken,
    ) -> Option<CoreEvent> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => self.session.cancel(),
            event = turn.next() => return event,
        }
        turn.next().await
    }

    fn failed(&mut self, error: &str) {
        self.screen.note(&failed_turn(error));
    }

    /// The next line as an answer; `None` when the input has ended or the turn is cancelled.
    async fn answer(&mut self, cancel: &CancellationToken) -> Option<String> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.session.cancel();
                None
            }
            line = self.lines.next() => Some(line.ok()??.trim().to_string()),
        }
    }

    /// Put a request of the turn to the person. Without an answer it is refused.
    async fn request(&mut self, event: &CoreEvent, cancel: &CancellationToken) {
        let id = event.payload["request_id"].as_str().unwrap_or_default();
        let data = event.payload.clone();
        let session = self.session.clone();
        // An answer the session does not take refuses the request, which would wait on otherwise.
        let refused = match event.kind.as_str() {
            kind::PERMISSION_REQUESTED => {
                let option = match serde_json::from_value(data) {
                    Ok(ask) => self.permission(&ask, cancel).await,
                    Err(_) => PermissionOption::REJECT_ONCE.into(),
                };
                session.answer_permission(id, &option).inspect_err(|_| {
                    let _ = session.answer_permission(id, PermissionOption::REJECT_ONCE);
                })
            }
            kind::QUESTION_REQUESTED => {
                let answer = match serde_json::from_value(data) {
                    Ok(question) => self.question(&question, cancel).await,
                    Err(_) => declined(),
                };
                session
                    .answer_question(id, answer)
                    .map(drop)
                    .inspect_err(|_| {
                        let _ = session.answer_question(id, declined());
                    })
            }
            _ => {
                let answer = match serde_json::from_value(data) {
                    Ok(plan) => self.plan(&plan, cancel).await,
                    Err(_) => decision(PlanDecision::Rejected),
                };
                session.answer_plan(id, answer).map(drop).inspect_err(|_| {
                    let _ = session.answer_plan(id, decision(PlanDecision::Rejected));
                })
            }
        };
        // (A cancel withdrew the request.)
        if let (Err(error), false) = (refused, cancel.is_cancelled()) {
            self.screen.note(&format!("ish code: {}", error.message));
        }
    }

    /// The option chosen.
    async fn permission(&mut self, ask: &PermissionAsk, cancel: &CancellationToken) -> String {
        let sandbox = ish_caps::LocalSandbox::new(&self.folder().to_string_lossy());
        let preview = approval_preview(&ask.tool, &sandbox, &ask.arguments);
        let preview = preview.unwrap_or_else(|_| {
            let arguments = collapsed_blanks(&visible(&ask.arguments.to_string()));
            format!("{}\n{arguments}", visible(&ask.title))
        });
        let tool = visible(&ask.tool);
        self.screen
            .note(&format!("\nApproval required for {tool}:\n{preview}"));
        if ask.masked {
            self.screen
                .note("A part of it is hidden: it holds a secret.");
        }
        if let Some(unconfined) = &ask.unconfined {
            let reason = visible(&unconfined.reason);
            self.screen
                .note(&format!("It runs outside the sandbox: {reason}"));
        }
        let more = lasting(ask);
        for (at, option) in more.iter().enumerate() {
            let name = visible(&option.name);
            self.screen.note(&format!("  {}. {name}", at + 1));
        }
        self.screen.ask("Proceed? [y/N]");
        let answer = self.answer(cancel).await.unwrap_or_default();
        permission_option(&answer, ask)
    }

    async fn question(
        &mut self,
        question: &QuestionRequested,
        cancel: &CancellationToken,
    ) -> QuestionAnswer {
        self.screen.note("");
        self.text(&question.question);
        for (at, option) in question.options.iter().enumerate() {
            let label = visible(&option.label);
            let more = option.description.as_deref();
            let more = more.map(|text| format!(": {}", visible(text)));
            let line = format!("  {}. {label}{}", at + 1, more.unwrap_or_default());
            self.screen.note(&line);
        }
        let ways = [
            (!question.options.is_empty()).then_some(if question.multiple {
                "numbers"
            } else {
                "a number"
            }),
            question.allow_text.then_some("your own words"),
            Some("nothing to skip it"),
        ];
        let ways: Vec<&str> = ways.into_iter().flatten().collect();
        loop {
            self.screen.ask(&format!("Answer ({}):", ways.join(", ")));
            let Some(answer) = self.answer(cancel).await.filter(|text| !text.is_empty()) else {
                return declined();
            };
            let words = answer.split([',', ' ']).filter(|word| !word.is_empty());
            let chosen: Option<std::collections::BTreeSet<String>> = words
                .map(|word| numbered(word, &question.options).map(|option| option.id.clone()))
                .collect();
            match chosen {
                Some(chosen) if chosen.len() == 1 || question.multiple => {
                    return QuestionAnswer {
                        selected: Some(chosen.into_iter().collect()),
                        ..QuestionAnswer::default()
                    }
                }
                _ if question.allow_text => {
                    return QuestionAnswer {
                        text: Some(answer),
                        ..QuestionAnswer::default()
                    }
                }
                _ => {}
            }
        }
    }

    async fn plan(&mut self, plan: &PlanPresented, cancel: &CancellationToken) -> PlanAnswer {
        self.screen.note(&format!("\nPlan {}:", plan.revision));
        self.text(&plan.text);
        for (at, option) in plan.options.iter().enumerate() {
            let name = visible(&option.name);
            self.screen.note(&format!("  {}. {name}", at + 1));
        }
        loop {
            self.screen
                .ask("Decide (a number, or what the plan must change):");
            let Some(answer) = self.answer(cancel).await else {
                return decision(PlanDecision::Rejected);
            };
            let approved = |mode| PlanAnswer {
                mode: Some(mode),
                ..decision(PlanDecision::Approved)
            };
            match numbered(&answer, &plan.options).map(|option| option.option_id) {
                Some(PlanOptionId::ApproveAuto) => return approved(Mode::Auto),
                Some(PlanOptionId::ApproveAsk) => return approved(Mode::Ask),
                Some(PlanOptionId::Reject) => return decision(PlanDecision::Rejected),
                None if answer.is_empty() => {}
                None => {
                    return PlanAnswer {
                        text: Some(answer),
                        ..decision(PlanDecision::ChangesRequested)
                    }
                }
            }
        }
    }

    /// Text of the model's, which cannot move the cursor or rewrite what is asked.
    fn text(&mut self, text: &str) {
        for line in visible_lines(text) {
            self.screen.note(&line);
        }
    }

    /// Close the session. One that began here and in which no turn was ever started is not kept; any other stays, also
    /// where its conversation is empty.
    async fn leave(&mut self) {
        let id = self.session.id().to_string();
        if self.options.resume.as_ref() != Some(&id) && !self.prompted {
            let _ = self.host.delete_session(&id).await;
            return;
        }
        self.screen.note(&format!(
            "To go on with this conversation: ish code --resume {id}"
        ));
        self.session.close().await;
    }
}

/// The options of a request beside a yes and a no.
fn lasting(ask: &PermissionAsk) -> Vec<&PermissionOption> {
    let once = [PermissionOption::ALLOW_ONCE, PermissionOption::REJECT_ONCE];
    let options = ask.options.iter();
    options
        .filter(|option| !once.contains(&option.option_id.as_str()))
        .collect()
}

/// Only a yes or the number of an option allows anything.
fn permission_option(typed: &str, ask: &PermissionAsk) -> String {
    if typed.eq_ignore_ascii_case("y") || typed.eq_ignore_ascii_case("yes") {
        return PermissionOption::ALLOW_ONCE.into();
    }
    match numbered(typed, &lasting(ask)) {
        Some(option) => option.option_id.clone(),
        None => PermissionOption::REJECT_ONCE.into(),
    }
}

/// The item whose number, counted from 1, is typed.
fn numbered<'a, T>(typed: &str, items: &'a [T]) -> Option<&'a T> {
    let number: usize = typed.parse().ok()?;
    items.get(number.checked_sub(1)?)
}

fn declined() -> QuestionAnswer {
    QuestionAnswer {
        declined: Some(true),
        ..QuestionAnswer::default()
    }
}

fn decision(decision: PlanDecision) -> PlanAnswer {
    PlanAnswer {
        decision,
        mode: None,
        text: None,
    }
}

/// The session's input, read on a thread of its own and only when asked.
struct Lines {
    ask: std::sync::mpsc::Sender<()>,
    read: tokio::sync::mpsc::Receiver<std::io::Result<Option<String>>>,
    /// A line is asked for and has not come: whoever waits next gets it.
    asked: bool,
}

impl Lines {
    fn of(mut input: impl BufRead + Send + 'static) -> Self {
        let (ask, asked) = std::sync::mpsc::channel();
        let (send, read) = tokio::sync::mpsc::channel(1);
        std::thread::spawn(move || {
            while asked.recv().is_ok() {
                let mut line = String::new();
                let outcome = input
                    .read_line(&mut line)
                    .map(|length| (length > 0).then_some(line));
                if send.blocking_send(outcome).is_err() {
                    break;
                }
            }
        });
        Self {
            ask,
            read,
            asked: false,
        }
    }

    /// The next line; `None` at the end of the input.
    async fn next(&mut self) -> Result<Option<String>, String> {
        if !self.asked && self.ask.send(()).is_err() {
            return Ok(None);
        }
        self.asked = true;
        let line = self.read.recv().await;
        self.asked = false;
        match line {
            Some(outcome) => outcome.map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }
}

/// Watches Ctrl-C for the session (see [`Interrupts`]).
fn spawn_interrupt_watcher(interrupts: Interrupts) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            match interrupts.interrupt() {
                Pressed::Cancelled => eprintln!("\nish code: turn cancelled"),
                Pressed::AlreadyHandled => {}
                Pressed::Leave => eprintln!(),
            }
        }
    })
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
pub(crate) mod tests;

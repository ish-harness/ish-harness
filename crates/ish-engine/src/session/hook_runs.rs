//! The user's hooks in a live session: when they run, and the events that say so.

use super::turn::{mask_value, Built, TurnSettings};
use super::user_hooks::{
    HookInput, HookMoment, HookOrigin, HookPhase, HookReport, HookStatus, HookTool, HookVerdict,
};
use super::Session;
use crate::settings::file::Origin;
use crate::types::ChatMessage;
use ish_data_plane::events::{
    kind, payload, HookEvent, HookOutcome, HookRun, HookSource, HookState, Mode, UiError,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Reports the runs of one event. A run that is cut off (the turn was cancelled, the session closes) ends as cancelled.
struct Reports<'a> {
    session: &'a Session,
    open: Option<HookRun>,
}

impl Reports<'_> {
    fn tell(&mut self, report: HookReport) {
        let started = HookRun {
            run_id: report.id,
            hook_id: report.hook_id,
            source: match report.origin {
                HookOrigin::User => HookSource::User,
                HookOrigin::Project { .. } => HookSource::Project,
            },
            event: report.hook,
            tool_call_id: report.tool_call_id.filter(|id| !id.is_empty()),
            state: HookState::Started,
            outcome: None,
            exit_code: None,
            duration_ms: None,
            message: None,
        };
        let run = match report.phase {
            HookPhase::Started => {
                self.open = Some(started.clone());
                started
            }
            HookPhase::Finished(result) => {
                self.open = None;
                HookRun {
                    state: HookState::Finished,
                    outcome: Some(match result.status {
                        HookStatus::Passed => HookOutcome::Ok,
                        HookStatus::Failed | HookStatus::NotStarted => HookOutcome::Failed,
                        HookStatus::TimedOut => HookOutcome::TimedOut,
                        HookStatus::Blocked => HookOutcome::Blocked,
                    }),
                    exit_code: result.exit_code.map(i64::from),
                    duration_ms: Some(result.duration_ms),
                    message: Some(result.message).filter(|text| !text.is_empty()),
                    ..started
                }
            }
        };
        self.session.emit(kind::HOOK_RUN, payload(&run));
    }
}

impl Drop for Reports<'_> {
    fn drop(&mut self) {
        if let Some(run) = self.open.take() {
            let run = HookRun {
                state: HookState::Finished,
                outcome: Some(HookOutcome::Cancelled),
                ..run
            };
            self.session.emit(kind::HOOK_RUN, payload(&run));
        }
    }
}

impl Session {
    /// Runs the hooks for `input`. A close of the session ends them.
    pub(super) async fn run_hooks(&self, input: &HookInput<'_>) -> HookVerdict {
        let read = match self.in_force() {
            Ok(read) => read,
            // What would have looked at the call is not known.
            Err(error) if input.event() == HookEvent::BeforeTool => {
                return HookVerdict::Blocked {
                    hook_id: String::new(),
                    message: format!(
                        "Blocked: the hooks that check this call cannot be read: {}",
                        error.message
                    ),
                }
            }
            Err(_) => return HookVerdict::Pass,
        };
        let Some(runner) = &read.runner else {
            return HookVerdict::Pass;
        };
        let hooks = read.hooks(&self.folder_store());
        self.run_these(runner, &hooks, input).await
    }

    async fn run_these(
        &self,
        runner: &super::user_hooks::HookRunner,
        hooks: &[super::user_hooks::Hook],
        input: &HookInput<'_>,
    ) -> HookVerdict {
        let mut reports = Reports {
            session: self,
            open: None,
        };
        let mut tell = |report| reports.tell(report);
        let now = HookMoment {
            turn_id: self.settings.turn_id.lock().clone(),
            mode: self.mode(),
        };
        // A hook is another program: it gets what a client gets, and no secret the run was given.
        let (mut text, mut arguments) = (String::new(), Value::Null);
        let input = match *input {
            HookInput::PromptSubmit { prompt } => {
                text.push_str(&self.mask(prompt));
                HookInput::PromptSubmit { prompt: &text }
            }
            HookInput::BeforeTool { tool } => {
                arguments.clone_from(tool.arguments);
                mask_value(&mut arguments, &self.hider());
                let arguments = &arguments;
                HookInput::BeforeTool {
                    tool: HookTool { arguments, ..tool },
                }
            }
            HookInput::AfterTool {
                tool,
                status,
                result,
            } => {
                // as one value: what an argument's name says is secret is hidden in the result too
                let mut told = json!({"arguments": tool.arguments, "result": result});
                mask_value(&mut told, &self.hider());
                arguments = told["arguments"].take();
                if let Value::String(masked) = told["result"].take() {
                    text = masked;
                }
                let arguments = &arguments;
                HookInput::AfterTool {
                    tool: HookTool { arguments, ..tool },
                    status,
                    result: &text,
                }
            }
            HookInput::SessionStart | HookInput::TurnEnd { .. } => *input,
        };
        tokio::select! {
            biased;
            () = self.closing.cancelled() => HookVerdict::Blocked {
                hook_id: String::new(),
                message: "The session is closing.".into(),
            },
            verdict = runner.run(hooks, &input, &now, &mut tell) => verdict,
        }
    }

    /// Runs the hooks for the start of the session that have not run since it was opened: those of a folder trusted
    /// meanwhile too.
    async fn start_hooks(&self) {
        let Ok(read) = self.in_force() else {
            return;
        };
        let Some(runner) = &read.runner else {
            return;
        };
        let mut hooks = read.hooks(&self.folder_store());
        hooks.retain(|hook| hook.event() == HookInput::SessionStart.event());
        // The user's own first.
        hooks.sort_by_key(|hook| *hook.origin() != Origin::User);
        // One at a time: one that a cancel kept from starting stays due.
        let each = async {
            for hook in &hooks {
                if !self.settings.began.lock().insert(hook.key()) {
                    continue;
                }
                let one = std::slice::from_ref(hook);
                let verdict = self.run_these(runner, one, &HookInput::SessionStart);
                if matches!(verdict.await, HookVerdict::Blocked { .. }) {
                    break;
                }
            }
        };
        let give_up = self.starts.lock().clone();
        tokio::select! {
            biased;
            () = give_up.cancelled() => {}
            () = each => {}
        }
    }

    /// Starts the session's MCP servers and what the settings files bring. `stop`: the server that makes the session
    /// closes, so nobody waits for them any more.
    pub(super) async fn open_servers(&self, stop: Option<CancellationToken>) {
        let stop = stop.unwrap_or_default();
        let opening = async {
            self.start_mcp_servers().await;
            self.begin_settings().await;
        };
        tokio::pin!(opening);
        tokio::select! {
            biased;
            () = stop.cancelled() => {
                self.starts.lock().cancel();
                opening.await;
            }
            () = &mut opening => {}
        }
    }

    /// Tells the client what waits for its trust, starts the servers of the settings files and runs the hooks for the
    /// start: the end of opening a session.
    pub(super) async fn begin_settings(&self) {
        self.tell_trust();
        self.sync_file_servers().await;
        self.start_hooks().await;
    }

    /// The agent for a turn that starts now, with the settings and folders of now.
    pub(super) async fn ready_agent(
        self: &Arc<Self>,
        origin: Option<&Value>,
        cancel: &CancellationToken,
        entering: Option<Mode>,
    ) -> (TurnSettings, Built) {
        let session = self.clone();
        let read = tokio::task::spawn_blocking(move || session.settings_of_turn()).await;
        let failed = match read {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(Ok(Err(error))),
            Err(error) if error.is_panic() => Some(Err(error.into_panic())),
            Err(_) => Some(Ok(Err(super::shutting_down()))),
        };
        if let Some(failed) = failed {
            return (self.turn_settings(), failed);
        }
        let begin = async {
            self.sync_file_servers().await;
            self.start_hooks().await;
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            () = begin => {}
        }
        // What the files just said counts from this turn on; a change from here on is told again at its end.
        self.settings.changed.store(false, Ordering::SeqCst);
        let mut settings = self.turn_settings();
        settings.entering = entering;
        let agent = self.build_turn_agent(&settings, origin, cancel);
        if let Ok(Ok(agent)) = &agent {
            self.follow_folders(agent.system_prompt.as_deref());
        }
        // Built again during the turn, the agent is that of the session's mode by then.
        settings.entering = None;
        (settings, agent)
    }

    /// Tells the model of the folders beside the one its tools work in.
    pub(super) fn name_folders(&self, agent: &mut super::TurnAgent) {
        let more = self.in_force().map(|read| read.more_folders());
        let more: Vec<_> = more.iter().flatten().map(|path| json!(path)).collect();
        if more.is_empty() {
            return;
        }
        let prompt = agent.system_prompt.get_or_insert_default();
        if !prompt.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(FURTHER_FOLDERS);
        prompt.push_str(&json!(more).to_string());
    }

    /// A stored conversation keeps the system prompt it began with. When a folder was added or
    /// removed since, the prompt of the turn that starts takes its place: it names the folders, and
    /// has what the added ones bring.
    fn follow_folders(&self, prompt: Option<&str>) {
        let Some(prompt) = prompt.filter(|prompt| !prompt.is_empty()) else {
            return;
        };
        if self.in_force().is_err() {
            return;
        }
        let given = self.hider().mask(prompt);
        let folders = |text: &str| {
            let named = text.rsplit_once(FURTHER_FOLDERS);
            named.map(|(_, named)| named.lines().next().unwrap_or_default().to_string())
        };
        // (Where the store takes nothing the turn says so; this is tried again at the next one.)
        let _ = self.commit::<_, UiError>(|state, _| {
            let first = state.history.first();
            let Some(first) = first.filter(|first| first["role"] == "system") else {
                return Ok(());
            };
            if folders(&text_of(&first["content"])) != folders(&given) {
                let mut history = state.history.clone();
                history[0] = json!(ChatMessage::system(&given)).into();
                state.rewrite_history(history);
            }
            Ok(())
        });
    }

    /// Before the prompt of a turn that has started.
    pub(super) async fn prompt_hooks(&self, cancel: &CancellationToken) {
        if self.settings.unread.load(Ordering::SeqCst) {
            return;
        }
        let prompt = {
            let state = self.state.lock();
            let message = state.history.last();
            message.map(|message| text_of(&message["content"]))
        };
        let prompt = prompt.unwrap_or_default();
        let input = HookInput::PromptSubmit { prompt: &prompt };
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            _ = self.run_hooks(&input) => {}
        }
    }

    pub(super) async fn turn_end_hooks(&self, stop_reason: &str) {
        if self.settings.unread.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.run_hooks(&HookInput::TurnEnd { stop_reason }).await;
    }
}

/// Before the folders beside the one the tools work in, at the end of a system prompt.
const FURTHER_FOLDERS: &str = "Further workspace folders, reached by absolute paths: ";

/// The text of a message.
fn text_of(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let parts = content.as_array().into_iter().flatten();
    let texts: Vec<&str> = parts.filter_map(|part| part["text"].as_str()).collect();
    texts.join("\n")
}

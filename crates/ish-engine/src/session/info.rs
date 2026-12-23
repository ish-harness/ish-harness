//! `session.info` and `session.list`: what a session is now, open or only stored.

use super::open_mark;
use super::pause::Ask;
use super::store::{CheckpointFiles, SessionState, SessionSummary};
use super::{ui_store_error, Session, SessionContext, SessionHost};
use ish_data_plane::events::{
    rfc3339, CommandRules, FolderPresence, FolderTrust, ListRequest, ListedSession, Mode,
    OptionsInForce, PendingRequests, SandboxMode, SandboxReason, SandboxState, SessionInfo,
    SessionPage, SessionUsage, UiError, WorkspaceFolder,
};
use std::path::Path;
use std::sync::Arc;

/// The most sessions a page of the list has, and how many it has when nobody says.
pub(crate) const LIST_PAGE: u64 = 100;

/// What an open session knows that its stored state does not say.
#[derive(Default)]
struct Live {
    turn_running: bool,
    pending: PendingRequests,
}

impl Session {
    fn live(&self) -> Live {
        let mut pending = PendingRequests::default();
        for request in self.pauses.pending() {
            let payload = request.payload();
            match request.ask {
                Ask::Permission(_) => pending.permissions.push(payload),
                Ask::Question(_) => pending.questions.push(payload),
                Ask::Plan(_) => pending.plan = Some(payload),
            }
        }
        Live {
            turn_running: self.turn_running(),
            pending,
        }
    }

    /// The session's folders, for the factory's questions about it.
    pub(crate) fn context_of(&self, state: &SessionState) -> SessionContext {
        context(Some(&self.id), state, self.client_backend())
    }
}

pub(super) fn context(
    id: Option<&str>,
    state: &SessionState,
    client: Option<Arc<dyn super::ClientBackend>>,
) -> SessionContext {
    SessionContext {
        session_id: id.map(str::to_string),
        cwd: state.cwd.clone(),
        folders: state.folders.clone(),
        mode: ish_data_plane::events::Mode::parse(&state.mode),
        config: state.config.clone(),
        settings: state.options.clone(),
        sandbox: state.sandbox,
        unconfined_allowed: state.unconfined_allowed,
        client,
    }
}

fn folder(path: &str) -> WorkspaceFolder {
    let there = Path::new(path).is_dir();
    WorkspaceFolder {
        path: path.to_string(),
        state: if there {
            FolderPresence::Present
        } else {
            FolderPresence::Missing
        },
    }
}

fn sandbox_mode(state: &SessionState) -> SandboxMode {
    state.sandbox.unwrap_or(SandboxMode::Workspace)
}

/// What confines the commands of a session.
fn sandbox(state: &SessionState) -> SandboxState {
    SandboxState::without_backend(sandbox_mode(state), SandboxReason::NoBackend)
}

fn usage(state: &SessionState) -> SessionUsage {
    let meter = state.meter();
    SessionUsage {
        session_cost_usd: meter.cost_usd(),
        context_used: meter.used,
        context_estimated: meter.estimated,
        context_window: meter.window,
        ..SessionUsage::default()
    }
}

/// ish's own folders that lie in a workspace folder.
fn excluded(_state: &SessionState) -> Vec<String> {
    Vec::new()
}

fn files_bytes(files: CheckpointFiles) -> u64 {
    files.bytes
}

fn command_rules() -> CommandRules {
    CommandRules::Asked
}

fn trust(_state: &SessionState) -> Vec<FolderTrust> {
    Vec::new()
}

impl SessionHost {
    /// `session.info` of a session, open here or only stored.
    pub fn info(&self, id: &str) -> Result<SessionInfo, UiError> {
        let session = self.session(id).ok();
        let summary = self.summary(id)?;
        let (state, live, options) = match &session {
            Some(session) => {
                let mut state = session.state.lock().clone();
                // what is stored leaves out what a running turn may still add
                state.set_meter(session.meter.read());
                (state, session.live(), session.config())
            }
            None => {
                let stored = self.store().load_state(id).map_err(ui_store_error)?;
                let state = stored.ok_or_else(|| UiError::session_not_found(id))?;
                let context = context(Some(id), &state, None);
                let options = super::with_values(self.factory().config_options(&context), &state);
                (state, Live::default(), options)
            }
        };
        let outputs = open_mark::outputs(self.store(), id).bytes();
        let stored = Stored {
            outputs_bytes: outputs + open_mark::mcp_outputs(self.store(), id).bytes(),
            summary,
        };
        Ok(described(stored, &state, live, options))
    }

    /// The stored sessions, the most recently used first.
    pub fn list(&self, request: &ListRequest) -> Result<SessionPage, UiError> {
        if let Some(cwd) = &request.cwd {
            if !Path::new(cwd).is_absolute() {
                return Err(UiError::invalid_argument("cwd must be an absolute path"));
            }
        }
        let limit = request.limit.unwrap_or(LIST_PAGE);
        if limit == 0 {
            return Err(UiError::invalid_argument("limit must be at least 1"));
        }
        // The cursor names the last session of the page before.
        let after = match &request.cursor {
            None => None,
            Some(cursor) => Some(
                cursor
                    .split_once(':')
                    .and_then(|(ms, id)| Some((ms.parse::<i64>().ok()?, id.to_string())))
                    .ok_or_else(|| UiError::invalid_argument("cursor is not one a list gave"))?,
            ),
        };
        let (rows, more) = self
            .store()
            .listed(
                &self.factory().agent_info().0,
                request.cwd.as_deref(),
                after.as_ref().map(|(ms, id)| (*ms, id.as_str())),
                limit.min(LIST_PAGE),
            )
            .map_err(ui_store_error)?;
        let last = rows.last().filter(|_| more);
        Ok(SessionPage {
            next_cursor: last.map(|row| {
                let summary = &row.summary;
                format!("{}:{}", summary.updated_ms, summary.session_id)
            }),
            sessions: rows
                .into_iter()
                .map(|row| ListedSession {
                    session_id: row.summary.session_id,
                    cwd: row.cwd,
                    folders: row.folders,
                    title: row.summary.title,
                    created_at: rfc3339(row.summary.created_ms),
                    updated_at: rfc3339(row.summary.updated_ms),
                    last_sequence: row.summary.last_sequence,
                    closed_reason: row.summary.closed_reason,
                })
                .collect(),
        })
    }
}

/// What the store says of a session beside its state.
struct Stored {
    summary: SessionSummary,
    /// The size of its stored tool output.
    outputs_bytes: u64,
}

fn described(
    stored: Stored,
    state: &SessionState,
    live: Live,
    config: Vec<ish_data_plane::events::ConfigOption>,
) -> SessionInfo {
    let summary = stored.summary;
    SessionInfo {
        title: state.title.clone(),
        title_source: state.title_source,
        mode: Mode::parse(&state.mode).unwrap_or(Mode::Auto),
        config,
        cwd: state.cwd.clone(),
        folders: state.folders.iter().map(|path| folder(path)).collect(),
        excluded: excluded(state),
        created_at: rfc3339(summary.created_ms),
        updated_at: rfc3339(summary.updated_ms),
        last_sequence: summary.last_sequence,
        hidden: state.undone.clone(),
        turn_running: live.turn_running,
        queue_held: state.queue.held().is_some(),
        pending: live.pending,
        plan: state.plan.clone(),
        usage: usage(state),
        files_bytes: files_bytes(state.checkpoint_files),
        outputs_bytes: stored.outputs_bytes,
        command_rules: command_rules(),
        sandbox: sandbox(state),
        trust: trust(state),
        options: OptionsInForce {
            settings: state.options.clone(),
            additional_folders: state.folders.clone(),
            sandbox: sandbox_mode(state),
        },
        session_id: summary.session_id,
    }
}

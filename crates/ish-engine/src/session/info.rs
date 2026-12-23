//! `session.info` and `session.list`: what a session is now, open or only stored.

use super::open_mark;
use super::pause::Ask;
use super::store::{CheckpointFiles, SessionState, SessionSummary};
use super::{ui_store_error, Session, SessionContext, SessionHost};
use ish_data_plane::events::{
    rfc3339, CommandRules, FolderPresence, FolderTrust, FoldersView, ListRequest, ListedSession,
    Mode, OptionsInForce, PendingRequests, SandboxState, SessionInfo, SessionPage, SessionUsage,
    UiError, WorkspaceFolder,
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
    trust: Vec<FolderTrust>,
    /// ish's own files that lie in a workspace folder.
    excluded: Vec<String>,
    /// ish reads the commands of the session's shell.
    reads_commands: bool,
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
        let read = self.settings_read();
        Live {
            turn_running: self.turn_running(),
            pending,
            trust: read.iter().flat_map(|read| read.trust()).collect(),
            excluded: self.own_files_in(&self.state.lock().clone()),
            reads_commands: read.is_some_and(|read| read.reads_commands()),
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
        folders: super::in_force::present_folders(&state.folders),
        mode: ish_data_plane::events::Mode::parse(&state.mode),
        config: state.config.clone(),
        settings: state.options.clone(),
        sandbox: state.sandbox,
        unconfined_allowed: state.unconfined_allowed,
        client,
    }
}

fn folder(path: &str) -> WorkspaceFolder {
    let there = super::in_force::added_folder(path).is_some();
    WorkspaceFolder {
        path: path.to_string(),
        state: if there {
            FolderPresence::Present
        } else {
            FolderPresence::Missing
        },
    }
}

pub(super) fn folders_view(state: &SessionState) -> FoldersView {
    FoldersView {
        cwd: state.cwd.clone(),
        folders: state.folders.iter().map(|path| folder(path)).collect(),
    }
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

fn files_bytes(files: CheckpointFiles) -> u64 {
    files.bytes
}

impl SessionHost {
    /// What the settings files would give the sandbox of the stored session `id`.
    fn sandbox_of_stored(
        &self,
        id: &str,
        state: &SessionState,
    ) -> Option<ish_data_plane::events::SandboxMode> {
        let factory = self.factory();
        let read = crate::session::in_force::InForce::read(
            id,
            &**factory,
            self.store(),
            state,
            None,
            None,
        )
        .ok()?;
        read.sandbox_mode(state.unconfined_allowed)
    }

    /// `session.info` of a session, open here or only stored.
    pub fn info(&self, id: &str) -> Result<SessionInfo, UiError> {
        let session = self.session(id).ok();
        let summary = self.summary(id)?;
        let (state, live, options, sandbox) = match &session {
            Some(session) => {
                let mut state = session.state.lock().clone();
                // what is stored leaves out what a running turn may still add
                state.set_meter(session.meter.read());
                let sandbox = session.sandbox_state();
                (state, session.live(), session.config(), sandbox)
            }
            None => {
                let stored = self.store().load_state(id).map_err(ui_store_error)?;
                let state = stored.ok_or_else(|| UiError::session_not_found(id))?;
                let context = context(Some(id), &state, None);
                let options = super::with_values(self.factory().config_options(&context), &state);
                // what this machine can confine may be tried out here for the first time, by a process
                let of_settings = off_the_worker(|| {
                    ish_caps::confine::status();
                    self.sandbox_of_stored(id, &state)
                });
                let sandbox = super::sandbox::of_stored(
                    &**self.factory(),
                    self.store(),
                    &context,
                    &state,
                    of_settings,
                );
                (state, Live::default(), options, sandbox)
            }
        };
        let outputs = open_mark::outputs(self.store(), id).bytes();
        let stored = Stored {
            outputs_bytes: outputs + open_mark::mcp_outputs(self.store(), id).bytes(),
            summary,
        };
        Ok(described(stored, &state, live, options, sandbox))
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
    sandbox: SandboxState,
) -> SessionInfo {
    let summary = stored.summary;
    SessionInfo {
        title: state.title.clone(),
        title_source: state.title_source,
        mode: Mode::parse(&state.mode).unwrap_or(Mode::Auto),
        config,
        cwd: state.cwd.clone(),
        folders: state.folders.iter().map(|path| folder(path)).collect(),
        excluded: live.excluded,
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
        command_rules: if live.reads_commands {
            CommandRules::Matched
        } else {
            CommandRules::Asked
        },
        trust: live.trust,
        options: OptionsInForce {
            settings: state.options.clone(),
            additional_folders: state.folders.clone(),
            sandbox: sandbox.mode,
        },
        sandbox,
        session_id: summary.session_id,
    }
}

/// Runs `work`, which blocks, without holding up a runtime's worker: the other tasks move to another one. A runtime
/// of one thread has none to move them to.
fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

#[cfg(test)]
mod off_the_worker_tests {
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_only_worker_goes_on_while_the_work_blocks() {
        let on_the_worker = tokio::spawn(async {
            let (ran, seen) = std::sync::mpsc::channel();
            tokio::spawn(async move { ran.send(()) });
            super::off_the_worker(|| seen.recv_timeout(std::time::Duration::from_secs(5)))
        });
        assert_eq!(on_the_worker.await.unwrap(), Ok(()));
    }
}

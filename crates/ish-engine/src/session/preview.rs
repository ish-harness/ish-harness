//! What a session would be if it were started now, for a client that starts it only when it is needed.

use super::commands::{workspace_of, WorkspaceCommands};
use super::{apart, info, options_of, sandbox, SessionHost};
use ish_data_plane::events::{ConfigOption, FolderTrust, SandboxState, SessionOptions, UiError};
use std::sync::Arc;

/// What [`SessionHost::start_session`] would start with now. Nothing of it is stored, and no hook or MCP server runs.
pub struct SessionPreview {
    /// As `Session::config`.
    pub config: Vec<ConfigOption>,
    pub sandbox: SandboxState,
    /// As `Session::programs_here`.
    pub programs_here: Vec<String>,
    /// As `Session::trust`.
    pub trust: Vec<FolderTrust>,
    /// As `Session::workspace_commands`.
    pub commands: Option<Arc<dyn WorkspaceCommands>>,
}

impl SessionHost {
    /// Refuses what [`Self::start_session`] would refuse of `options`.
    pub async fn preview_session(
        &self,
        options: &SessionOptions,
    ) -> Result<SessionPreview, UiError> {
        super::confinement_known().await;
        let (state, read) = self.prepared("", options, None)?;
        let factory = &**self.factory();
        let context = info::context(None, &state, None);
        let mut config = options_of(factory, &context, &state);
        if !factory.given("models") {
            read.offer_models(&mut config, factory);
        }
        let of_settings = read.sandbox_mode(state.unconfined_allowed, super::mode_of(&state));
        let sandbox = sandbox::of_stored(factory, self.store(), &context, &state, of_settings);
        let commands = state.options.commands;
        Ok(SessionPreview {
            commands: commands.then(|| workspace_of(factory, &context, &config)),
            trust: read.trust(),
            programs_here: apart::of_session(factory, &options.mcp_servers, Some(&read)),
            config,
            sandbox,
        })
    }
}

//! The Agent Client Protocol (ACP) state machine pieces shared by every ACP entry point.
//!
//! * wire types come from the official `agent-client-protocol` crate (pinned `=5.9.0`, which pins
//!   `agent-client-protocol-schema =1.25.0`, protocol version 1); the JSON schema it implements is
//!   vendored under `vendored/` and `schema::agreement` fails when crate and file disagree;
//! * [`jsonrpc`] frames and classifies messages;
//! * [`mapping`] turns core events into ACP messages and ACP requests into core operations.
//!
//! The wired runner over any `AsyncRead`/`AsyncWrite` lives in `ish-engine` (`acp::serve_acp`).

pub mod jsonrpc;
pub mod mapping;
pub mod schema;

/// The protocol version ish speaks (ACP protocol version 1).
pub const PROTOCOL_VERSION: u16 = 1;

/// ACP method names ish handles (agent side) and uses (client side).
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTHENTICATE: &str = "authenticate";
    pub const AUTH_STATUS: &str = "auth/status";
    pub const AUTH_STATUS_UPDATE: &str = "auth/status_update";
    pub const LOGOUT: &str = "logout";
    pub const SESSION_NEW: &str = "session/new";
    pub const SESSION_LOAD: &str = "session/load";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_SET_MODE: &str = "session/set_mode";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_CLOSE: &str = "session/close";
    pub const SESSION_DELETE: &str = "session/delete";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    pub const FS_READ_TEXT_FILE: &str = "fs/read_text_file";
    pub const FS_WRITE_TEXT_FILE: &str = "fs/write_text_file";
    pub const TERMINAL_CREATE: &str = "terminal/create";
    pub const TERMINAL_OUTPUT: &str = "terminal/output";
    pub const TERMINAL_WAIT_FOR_EXIT: &str = "terminal/wait_for_exit";
    pub const TERMINAL_KILL: &str = "terminal/kill";
    pub const TERMINAL_RELEASE: &str = "terminal/release";
    /// ish extension notification for core events with no ACP counterpart.
    pub const ISH_SESSION_EVENT: &str = "_ish/session_event";
}

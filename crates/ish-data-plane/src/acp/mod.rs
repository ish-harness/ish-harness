//! The Agent Client Protocol (ACP) state machine pieces shared by every ACP entry point.
//!
//! * wire types come from the official `agent-client-protocol` crate (pinned `=5.9.0`, which pins
//!   `agent-client-protocol-schema =1.25.0`, protocol version 1); the JSON schema it implements is
//!   vendored under `vendored/` and `schema::agreement` fails when crate and file disagree;
//! * [`jsonrpc`] frames and classifies messages;
//! * [`mapping`] turns core events into ACP messages and ACP requests into core operations;
//! * [`client`] knows what a client can do and how a question and a plan are asked.
//!
//! The wired runner over any `AsyncRead`/`AsyncWrite` lives in `ish-engine` (`acp::serve_acp`).

pub mod client;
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
    pub const SESSION_RESUME: &str = "session/resume";
    pub const SESSION_SET_TITLE: &str = "session/set_title";
    pub const SESSION_PROMPT: &str = "session/prompt";
    pub const SESSION_CANCEL: &str = "session/cancel";
    pub const SESSION_SET_MODE: &str = "session/set_mode";
    pub const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    pub const SESSION_CLOSE: &str = "session/close";
    pub const SESSION_DELETE: &str = "session/delete";
    pub const SESSION_LIST: &str = "session/list";
    pub const SESSION_UPDATE: &str = "session/update";
    pub const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    pub const ELICITATION_CREATE: &str = "elicitation/create";
    /// Withdraws a request that was answered elsewhere.
    pub const CANCEL_REQUEST: &str = "$/cancel_request";
    pub const FS_READ_TEXT_FILE: &str = "fs/read_text_file";
    pub const FS_WRITE_TEXT_FILE: &str = "fs/write_text_file";
    pub const TERMINAL_CREATE: &str = "terminal/create";
    pub const TERMINAL_OUTPUT: &str = "terminal/output";
    pub const TERMINAL_WAIT_FOR_EXIT: &str = "terminal/wait_for_exit";
    pub const TERMINAL_KILL: &str = "terminal/kill";
    pub const TERMINAL_RELEASE: &str = "terminal/release";
    /// ish extension notification for core events with no ACP counterpart.
    pub const ISH_SESSION_EVENT: &str = "_ish/session_event";
    pub const ISH_QUEUE_ADD: &str = "_ish/session/queue/add";
    pub const ISH_QUEUE_LIST: &str = "_ish/session/queue/list";
    pub const ISH_QUEUE_UPDATE: &str = "_ish/session/queue/update";
    pub const ISH_QUEUE_REMOVE: &str = "_ish/session/queue/remove";
    pub const ISH_QUEUE_RESUME: &str = "_ish/session/queue/resume";
    pub const ISH_PLAN_ANSWER: &str = "_ish/session/plan/answer";
    pub const ISH_RULES_LIST: &str = "_ish/session/rules/list";
    pub const ISH_RULES_REMOVE: &str = "_ish/session/rules/remove";
    pub const ISH_TRUST_GET: &str = "_ish/session/trust/get";
    pub const ISH_TRUST_SET: &str = "_ish/session/trust/set";
    pub const ISH_FOLDERS_ADD: &str = "_ish/session/folders/add";
    pub const ISH_FOLDERS_REMOVE: &str = "_ish/session/folders/remove";
    pub const ISH_CHECKPOINTS_LIST: &str = "_ish/session/checkpoints/list";
    pub const ISH_CHECKPOINTS_PREVIEW: &str = "_ish/session/checkpoints/preview";
    pub const ISH_CHECKPOINTS_RESTORE: &str = "_ish/session/checkpoints/restore";
    pub const ISH_CHECKPOINTS_CLEAR_FILES: &str = "_ish/session/checkpoints/clear_files";
    pub const ISH_CHANGES: &str = "_ish/session/changes";
    pub const ISH_INFO: &str = "_ish/session/info";
    pub const ISH_HISTORY: &str = "_ish/session/history";
    pub const ISH_SEARCH: &str = "_ish/session/search";
    pub const ISH_FORK: &str = "_ish/session/fork";
    pub const ISH_COMPACT: &str = "_ish/session/compact";
    pub const ISH_JOBS_LIST: &str = "_ish/session/jobs/list";
    pub const ISH_JOBS_END: &str = "_ish/session/jobs/end";
    pub const ISH_JOBS_OUTPUT: &str = "_ish/session/jobs/output";

    /// The extension requests, each with the members and the result of its HTTP route.
    pub const ISH_REQUESTS: &[&str] = &[
        ISH_QUEUE_ADD,
        ISH_QUEUE_LIST,
        ISH_QUEUE_UPDATE,
        ISH_QUEUE_REMOVE,
        ISH_QUEUE_RESUME,
        ISH_PLAN_ANSWER,
        ISH_RULES_LIST,
        ISH_RULES_REMOVE,
        ISH_TRUST_GET,
        ISH_TRUST_SET,
        ISH_FOLDERS_ADD,
        ISH_FOLDERS_REMOVE,
        ISH_CHECKPOINTS_LIST,
        ISH_CHECKPOINTS_PREVIEW,
        ISH_CHECKPOINTS_RESTORE,
        ISH_CHECKPOINTS_CLEAR_FILES,
        ISH_CHANGES,
        ISH_INFO,
        ISH_HISTORY,
        ISH_SEARCH,
        ISH_FORK,
        ISH_COMPACT,
        ISH_JOBS_LIST,
        ISH_JOBS_END,
        ISH_JOBS_OUTPUT,
    ];
}

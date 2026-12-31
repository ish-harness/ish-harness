//! The payloads of the session events, one type for each kind. Whoever sends an event builds its
//! payload from the type here; the word lists are closed.

use super::ops::words;
use super::{
    Attribution, ChangeStatus, CheckpointSource, CompactStatus, ContentPart, FilesConfinement,
    FoldersView, HoldReason, Mode, NetworkConfinement, PathReason, PermissionOption, PlanOutcome,
    QuestionOption, QuestionOutcome, QueuedMessage, RecordReason, RecordedFiles, Rule, TitleSource,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// A payload as the event carries it.
pub fn payload(of: impl Serialize) -> Value {
    json!(of)
}

// ----- turns -----

words! {
    /// What started a turn.
    TurnSource {
        Prompt = "prompt",
        Queue = "queue",
        Command = "command",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnStart {
    pub turn_id: String,
    pub prompt: Vec<ContentPart>,
    pub source: TurnSource,
    /// The waiting message that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// The command it runs, without the slash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

words! {
    QueueChange {
        Added = "added",
        Updated = "updated",
        Removed = "removed",
        Delivered = "delivered",
        Held = "held",
        Released = "released",
    }
}

words! {
    /// How a waiting message reached the agent.
    DeliveredAs {
        Prompt = "prompt",
        Steer = "steer",
    }
}

words! {
    /// Why the queue is held, or why a message left it.
    QueueReason {
        Cancelled = "cancelled",
        TurnFailed = "turn_failed",
        Reloaded = "reloaded",
        Restored = "restored",
        /// The input guardrail refused the message.
        Blocked = "blocked",
    }
}

impl From<HoldReason> for QueueReason {
    fn from(reason: HoldReason) -> Self {
        match reason {
            HoldReason::Cancelled => Self::Cancelled,
            HoldReason::TurnFailed => Self::TurnFailed,
            HoldReason::Reloaded => Self::Reloaded,
            HoldReason::Restored => Self::Restored,
        }
    }
}

/// `queue_changed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueChanged {
    pub change: QueueChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<QueuedMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_as: Option<DeliveredAs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<QueueReason>,
}

words! {
    ModeReason {
        Set = "set",
        PlanApproved = "plan_approved",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeChanged {
    pub mode: Mode,
    pub reason: ModeReason,
}

// ----- questions, plans, permissions -----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequested {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The subagent that asks. None: the session's own agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub question: String,
    pub options: Vec<QuestionOption>,
    pub multiple: bool,
    pub allow_text: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionResolved {
    pub request_id: String,
    pub outcome: QuestionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

words! {
    /// The answers a presented plan offers.
    PlanOptionId {
        ApproveAsk = "approve_ask",
        ApproveAuto = "approve_auto",
        Reject = "reject",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanOption {
    pub option_id: PlanOptionId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanPresented {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The subagent that asks. None: the session's own agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub revision: u64,
    pub text: String,
    pub options: Vec<PlanOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanResolved {
    pub request_id: String,
    pub outcome: PlanOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// The change a `write` or `edit` asks permission for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDiff {
    pub path: String,
    /// None: the file is new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
}

/// A command asks to run outside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnconfinedAsk {
    /// Why, in the agent's words.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequested {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The subagent that asks. None: the session's own agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(flatten)]
    pub ask: PermissionAsk,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// What a permission request asks for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionAsk {
    pub tool: String,
    pub kind: String,
    pub title: String,
    pub arguments: Value,
    pub locations: Vec<Value>,
    pub options: Vec<PermissionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<PermissionDiff>,
    /// Why there is no diff of a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_omitted: Option<super::DiffOmitted>,
    /// A part of what is asked for is hidden: it holds a secret.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub masked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfined: Option<UnconfinedAsk>,
}

words! {
    /// How a permission request ended (an option id, or one of the next three), or why a call was
    /// refused without a request (the last six).
    PermissionOutcome {
        AllowOnce = "allow_once",
        AllowSession = "allow_session",
        AllowProject = "allow_project",
        RejectOnce = "reject_once",
        RejectSession = "reject_session",
        Cancelled = "cancelled",
        Interrupted = "interrupted",
        TimedOut = "timed_out",
        Rule = "rule",
        Hook = "hook",
        Policy = "policy",
        /// Nobody can answer in this session.
        NotInteractive = "not_interactive",
        /// The session's mode does not let the tool run.
        Mode = "mode",
        /// It names one of ish's own files, which are in no workspace.
        Excluded = "excluded",
    }
}

words! {
    /// The `refused` of a `tool_end`: why the call did not run. A call that ran has none.
    RefusedBy {
        /// The user rejected it.
        User = "user",
        Rule = "rule",
        Hook = "hook",
        Policy = "policy",
        Mode = "mode",
        Excluded = "excluded",
        NotInteractive = "not_interactive",
        UnknownTool = "unknown_tool",
        InvalidArguments = "invalid_arguments",
    }
}

impl RefusedBy {
    /// The outcome of the `permission_resolved` that says so without a request. None: the user was
    /// asked, or it was no question of permission.
    pub fn outcome(self) -> Option<PermissionOutcome> {
        match self {
            Self::Rule => Some(PermissionOutcome::Rule),
            Self::Hook => Some(PermissionOutcome::Hook),
            Self::Policy => Some(PermissionOutcome::Policy),
            Self::Mode => Some(PermissionOutcome::Mode),
            Self::Excluded => Some(PermissionOutcome::Excluded),
            Self::NotInteractive => Some(PermissionOutcome::NotInteractive),
            Self::User | Self::UnknownTool | Self::InvalidArguments => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionResolved {
    /// None: the call was refused without a request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub outcome: PermissionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_id: Option<String>,
}

// ----- rules, trust, folders, hooks -----

words! {
    RuleChange {
        Added = "added",
        Removed = "removed",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesChanged {
    pub change: RuleChange,
    pub rule: Rule,
}

/// `folders_changed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldersChanged {
    #[serde(flatten)]
    pub folders: FoldersView,
    /// ish's own folders inside a workspace folder.
    pub excluded: Vec<String>,
}

words! {
    HookEvent {
        SessionStart = "session_start",
        PromptSubmit = "prompt_submit",
        BeforeTool = "before_tool",
        AfterTool = "after_tool",
        TurnEnd = "turn_end",
    }
}

words! {
    HookSource {
        User = "user",
        Project = "project",
    }
}

words! {
    HookState {
        Started = "started",
        Finished = "finished",
    }
}

words! {
    HookOutcome {
        Ok = "ok",
        Blocked = "blocked",
        Failed = "failed",
        TimedOut = "timed_out",
        Cancelled = "cancelled",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRun {
    pub run_id: String,
    pub hook_id: String,
    pub source: HookSource,
    pub event: HookEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub state: HookState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<HookOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ----- tool calls -----

/// What `tool_start` says of the decision that let a call through; beside the call's members.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolStartExtras {
    /// The rule that allowed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_by: Option<String>,
    /// What confines this one `bash` call. A call that asks to run outside and may ask shows `off`, also when it is
    /// then refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confinement: Option<ToolConfinement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolConfinement {
    pub files: FilesConfinement,
    pub network: NetworkConfinement,
}

/// The `output` of a `tool_update`: a piece of what a running command printed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Where the piece begins, in bytes of the command's output.
    pub offset: u64,
    pub text: String,
    /// Output between the last piece and this one is left out.
    pub truncated: bool,
}

// ----- checkpoints and changed files -----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointCreated {
    pub checkpoint_id: String,
    pub number: u64,
    pub source: CheckpointSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub files: RecordedFiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RecordReason>,
    pub not_recorded: Vec<PathReason>,
}

/// `checkpoints_changed`: file copies were cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointsChanged {
    /// The number of the last checkpoint without copies.
    pub cleared_through: u64,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub status: ChangeStatus,
    pub attribution: Attribution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesChanged {
    pub turn_id: String,
    /// The first [`super::limits::CHANGED_FILES`].
    pub files: Vec<FileChange>,
    pub truncated: bool,
}

// ----- the session -----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfoChanged {
    pub title: String,
    pub title_source: TitleSource,
}

/// `session_forked`: the first event after the copied log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForked {
    pub from_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
}

words! {
    CompactionTrigger {
        Automatic = "automatic",
        Requested = "requested",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionStarted {
    pub compaction_id: String,
    pub trigger: CompactionTrigger,
}

/// The members of `compaction` beside those of the run's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionEnded {
    pub compaction_id: String,
    pub status: CompactStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The members of `usage` that speak of the session; null: not known.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionMeter {
    pub context_used: Option<u64>,
    /// `context_used` was estimated, not reported by the model (after a compaction).
    #[serde(default)]
    pub context_estimated: bool,
    pub context_window: Option<u64>,
    pub session_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Warning {
    /// One of [`warning_code`], or the code of a warning of the run.
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Warning {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            path: None,
        }
    }
}

/// The codes of the warnings a session gives by itself.
pub mod warning_code {
    /// The file copies of the session take much space.
    pub const CHECKPOINT_FILES_LARGE: &str = "checkpoint_files_large";
    /// Not every file could be copied.
    pub const CHECKPOINT_FILES_PARTIAL: &str = "checkpoint_files_partial";
    /// What the session changes is not recorded any more.
    pub const CHANGE_RECORDING_STOPPED: &str = "change_recording_stopped";
    /// Hooks or MCP servers of a settings file were not started.
    pub const PROGRAMS_NOT_STARTED: &str = "programs_not_started";
    /// A settings file, or a value in it, is not used. While a project's file cannot be read, none of it counts and
    /// changes are asked about.
    pub const SETTINGS_FILE_INVALID: &str = "settings_file_invalid";
    /// The process ended during a restore, and a file could not be put in place.
    pub const RESTORE_CUT_SHORT: &str = "restore_cut_short";
}

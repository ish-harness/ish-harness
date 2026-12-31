//! Requests, answers and records of the session operations, one shape for ACP, HTTP and the SDKs.
//! Every `*_at` member is an RFC 3339 UTC text. The word lists of the enums here are closed.

use super::{ConfigOption, ContentPart, HookEvent, JobInfo, Mode, UiError, UiErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// An RFC 3339 UTC text of Unix milliseconds.
pub fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339()
}

/// The limits of the session operations.
pub mod limits {
    /// The most events of one `session.history` page.
    pub const HISTORY_PAGE: u64 = 1_000;
    /// How many events a page has when no number is named.
    pub const HISTORY_PAGE_DEFAULT: u64 = 200;
    /// Sessions of one `session.list` page.
    pub const LIST_PAGE: u64 = 100;
    /// Sessions of one `session.search` page, and how many it has when none are named.
    pub const SEARCH_PAGE: u64 = 100;
    pub const SEARCH_PAGE_DEFAULT: u64 = 20;
    /// Bytes of one `session.job_output` answer.
    pub const JOB_OUTPUT_BYTES: u64 = 1024 * 1024;
    /// Characters of a title.
    pub const TITLE_CHARS: usize = 200;
    /// Characters of the instructions of `session.compact`.
    pub const COMPACT_INSTRUCTIONS_CHARS: usize = 4_000;
    /// Messages that wait at one time.
    pub const QUEUED_MESSAGES: usize = 32;
    /// Paths a `files_changed` event names.
    pub const CHANGED_FILES: usize = 200;
    /// Paths of each list a `checkpoint_restored` event names.
    pub const RESTORED_PATHS: usize = 200;
}

/// An enum whose JSON form is one word of a closed list.
macro_rules! words {
    ($(#[$doc:meta])* $name:ident { $($(#[$member_doc:meta])* $member:ident = $word:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$member_doc])* #[serde(rename = $word)] $member),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$member),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$member => $word),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|item| item.as_str() == text)
            }
        }
    };
}
pub(super) use words;

// ----- messages while a turn runs -----

words! {
    /// How a message sent during a turn reaches the agent.
    Delivery {
        /// It starts the next turn.
        Queue = "queue",
        /// It is given to the running turn at its next safe point.
        Steer = "steer",
    }
}

words! {
    /// Why waiting messages start no turn by themselves.
    HoldReason {
        Cancelled = "cancelled",
        TurnFailed = "turn_failed",
        Reloaded = "reloaded",
        Restored = "restored",
    }
}

/// `session.enqueue`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnqueueRequest {
    pub parts: Vec<ContentPart>,
    #[serde(default = "Delivery::default_queue")]
    pub delivery: Delivery,
    /// The client's own id for the message: sent again with the same content it adds nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

impl Delivery {
    fn default_queue() -> Self {
        Delivery::Queue
    }
}

words! {
    EnqueueState {
        Waiting = "waiting",
        Started = "started",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Enqueued {
    pub message_id: String,
    pub state: EnqueueState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub held: bool,
}

/// A message that waits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub message_id: String,
    pub position: u64,
    pub delivery: Delivery,
    pub parts: Vec<ContentPart>,
    pub created_at: String,
}

/// `session.queue`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueView {
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<HoldReason>,
    pub messages: Vec<QueuedMessage>,
}

/// `session.update_queued`; a member left out stays as it is.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<ContentPart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
}

/// `session.resume_queue`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueResumed {
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

// ----- questions and plans -----

/// One answer a question offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `session.answer_question`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declined: Option<bool>,
}

words! {
    QuestionOutcome {
        Answered = "answered",
        Declined = "declined",
        TimedOut = "timed_out",
        Cancelled = "cancelled",
        Interrupted = "interrupted",
    }
}

words! {
    PlanDecision {
        Approved = "approved",
        Rejected = "rejected",
        ChangesRequested = "changes_requested",
    }
}

/// `session.answer_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanAnswer {
    pub decision: PlanDecision,
    /// `auto` or `ask`: the mode an approved plan is carried out in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// The changes the user wants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

words! {
    PlanOutcome {
        Approved = "approved",
        Rejected = "rejected",
        ChangesRequested = "changes_requested",
        TimedOut = "timed_out",
        Cancelled = "cancelled",
        Interrupted = "interrupted",
    }
}

words! {
    PlanState {
        Presented = "presented",
        Approved = "approved",
        Rejected = "rejected",
        ChangesRequested = "changes_requested",
        /// It is no longer open, and the user did not decide.
        Undecided = "undecided",
    }
}

words! {
    /// Why a plan is undecided.
    PlanReason {
        TimedOut = "timed_out",
        Cancelled = "cancelled",
        Interrupted = "interrupted",
    }
}

/// The latest plan the agent presented, as the session stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPlan {
    pub request_id: String,
    pub revision: u64,
    pub text: String,
    pub state: PlanState,
    /// Only with `undecided`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<PlanReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    pub updated_at: String,
}

// ----- permission rules -----

words! {
    RuleEffect {
        Allow = "allow",
        Ask = "ask",
        Reject = "reject",
    }
}

words! {
    RuleScope {
        Session = "session",
        Project = "project",
        UserFile = "user_file",
        ProjectFile = "project_file",
    }
}

words! {
    RuleKind {
        /// `words`: simple commands that begin with exactly these words.
        CommandPrefix = "command_prefix",
        /// `command`: the identical whole text of a call.
        CommandExact = "command_exact",
        /// `folder`: `write` and `edit` of files in that folder and below.
        Edit = "edit",
        /// `tool`: any other of ish's tools by name.
        Tool = "tool",
        /// `tool`: a function of the application, by name.
        AppTool = "app_tool",
        /// `server` and `tool`: one tool of one MCP server.
        McpTool = "mcp_tool",
    }
}

/// A permission rule. Which of `words`, `command`, `folder`, `tool` and `server` it has follows
/// from its kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub rule_id: String,
    pub effect: RuleEffect,
    pub scope: RuleScope,
    pub kind: RuleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The folder a command must run in for the rule to cover it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The rule also covers running the command outside the sandbox.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfined: bool,
    /// What the rule covers, in words for the user.
    pub text: String,
    pub created_at: String,
}

/// One answer a permission request offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    /// ACP's word: `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub kind: String,
    /// The rules this answer adds, one for each simple command not yet covered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
}

impl PermissionOption {
    pub const ALLOW_ONCE: &'static str = "allow_once";
    pub const ALLOW_SESSION: &'static str = "allow_session";
    pub const ALLOW_PROJECT: &'static str = "allow_project";
    pub const REJECT_ONCE: &'static str = "reject_once";
    pub const REJECT_SESSION: &'static str = "reject_session";

    fn once(id: &str, name: &str) -> Self {
        Self {
            option_id: id.into(),
            name: name.into(),
            kind: id.into(),
            rules: Vec::new(),
        }
    }

    /// The two options every request has.
    pub fn once_options() -> Vec<Self> {
        vec![
            Self::once(Self::ALLOW_ONCE, "Allow once"),
            Self::once(Self::REJECT_ONCE, "Reject once"),
        ]
    }
}

// ----- trust and folders -----

words! {
    TrustState {
        /// The folder has no settings file.
        None = "none",
        Untrusted = "untrusted",
        Trusted = "trusted",
        Declined = "declined",
    }
}

words! {
    TrustDecision {
        Trusted = "trusted",
        Declined = "declined",
    }
}

/// `session.set_trust`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTrust {
    pub path: String,
    pub decision: TrustDecision,
    /// The hash of what the user was shown: refused when the folder has changed since.
    pub content_hash: String,
}

words! {
    McpTransportKind {
        Stdio = "stdio",
        Http = "http",
        Sse = "sse",
    }
}

/// An MCP server a project's settings start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedMcpServer {
    pub name: String,
    pub transport: McpTransportKind,
    /// The program and its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The environment variables it receives.
    pub env_from: Vec<String>,
    pub headers_from: Vec<String>,
}

/// A hook a project's settings run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedHook {
    pub event: HookEvent,
    pub command: Vec<String>,
    /// The tools it runs for; absent: every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

/// A program or script of a workspace folder that a project's settings start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedFile {
    pub path: String,
    /// The content hash covers it.
    pub covered: bool,
}

/// What trusting a folder's settings file would allow.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrustAsks {
    pub mcp_servers: Vec<AskedMcpServer>,
    pub allow_rules: Vec<String>,
    pub hooks: Vec<AskedHook>,
    pub files: Vec<AskedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<AskedSandbox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The sandbox a project's settings ask for, by mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AskedSandbox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<SandboxMode>,
}

/// The trust of one workspace folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderTrust {
    pub path: String,
    pub settings_path: String,
    pub state: TrustState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    pub asks: TrustAsks,
    /// Why the settings file cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

words! {
    FolderPresence {
        Present = "present",
        Missing = "missing",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFolder {
    pub path: String,
    /// The folder of this machine that `path` is in the session's sandbox, where the names differ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    pub state: FolderPresence,
}

/// `session.add_folder` and `session.remove_folder`: the folders after the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldersView {
    pub cwd: Option<String>,
    pub folders: Vec<WorkspaceFolder>,
}

// ----- the command sandbox -----

words! {
    SandboxMode {
        /// Write in the workspace folders, no network.
        Workspace = "workspace",
        /// The same with the network.
        WorkspaceNetwork = "workspace_network",
        /// Not confined.
        Off = "off",
        /// In a container of this machine, without network.
        Container = "container",
        /// The same with a network.
        ContainerNetwork = "container_network",
        /// In a sandbox the application supplies.
        App = "app",
    }
}

impl SandboxMode {
    /// Whether commands run in a sandbox apart from this machine's own files and processes.
    pub fn is_apart(self) -> bool {
        match self {
            SandboxMode::Container | SandboxMode::ContainerNetwork | SandboxMode::App => true,
            SandboxMode::Workspace | SandboxMode::WorkspaceNetwork | SandboxMode::Off => false,
        }
    }
}

words! {
    FilesConfinement {
        /// Writing outside the write roots is refused.
        Enforced = "enforced",
        /// Asked for, but it is not refused.
        NotEnforced = "not_enforced",
        /// Not asked for.
        Off = "off",
        /// Left to the container engine or the application's sandbox; ish has not tried it.
        Delegated = "delegated",
    }
}

words! {
    NetworkConfinement {
        /// No connection can be made.
        Enforced = "enforced",
        /// Asked for, but not or not fully refused.
        NotEnforced = "not_enforced",
        /// Confined with the network on.
        Allowed = "allowed",
        /// Not confined.
        Off = "off",
        /// Left to the container engine or the application's sandbox; ish has not tried it.
        Delegated = "delegated",
    }
}

words! {
    ConfinementBackend {
        Seatbelt = "seatbelt",
        Landlock = "landlock",
        Docker = "docker",
        Podman = "podman",
        App = "app",
        None = "none",
    }
}

words! {
    /// Why something asked for is not enforced.
    SandboxReason {
        UnsupportedPlatform = "unsupported_platform",
        NoBackend = "no_backend",
        NetworkFilterMissing = "network_filter_missing",
        ProbeFailed = "probe_failed",
    }
}

words! {
    /// What a confined command can still do.
    SandboxLimit {
        HookProgramsWritable = "hook_programs_writable",
        GitConfigWritable = "git_config_writable",
        CredentialsReadable = "credentials_readable",
        KeysReadable = "keys_readable",
        UnixSocketsReachable = "unix_sockets_reachable",
        IoUringReachable = "io_uring_reachable",
        FileMetadataWritable = "file_metadata_writable",
        ProcessesReachable = "processes_reachable",
        SelinuxLabelsOff = "selinux_labels_off",
    }
}

impl SandboxLimit {
    /// What the user must hear without asking: which files in the workspace folders `limits` leave open because this
    /// Linux gives commands no mount namespace, and what helps. `None` where commands have one, and where nothing of
    /// that kind is open.
    pub fn open_files(limits: &[Self]) -> Option<String> {
        // This one is open for that reason alone, and always then; the others also have reasons of their own.
        if !limits.contains(&Self::FileMetadataWritable) {
            return None;
        }
        let named = limits.iter().filter_map(|limit| match limit {
            Self::GitConfigWritable => Some("git's settings and hooks"),
            Self::HookProgramsWritable => Some("ish's settings and the programs its hooks run"),
            Self::CredentialsReadable => {
                Some("ish's own files such as its database (and read them)")
            }
            Self::KeysReadable => Some("your keys and logins (and read them)"),
            _ => None,
        });
        let named: Vec<&str> = named.collect();
        (!named.is_empty()).then(|| {
            format!(
                "this Linux gives commands no mount namespace, so in the workspace folders they can also change {}; to prevent it, allow unprivileged user namespaces (on Ubuntu: `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`)",
                named.join(", ")
            )
        })
    }
}

/// What confines a session's commands (`info.sandbox`, `sandbox_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxState {
    pub mode: SandboxMode,
    pub files: FilesConfinement,
    pub network: NetworkConfinement,
    pub backend: ConfinementBackend,
    pub write_roots: Vec<String>,
    pub limits: Vec<SandboxLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SandboxReason>,
}

impl SandboxState {
    /// The state of a session whose commands run in a sandbox apart: ish leaves the confining to `backend`.
    pub fn apart(mode: SandboxMode, backend: ConfinementBackend, write_roots: Vec<String>) -> Self {
        let confinement = CallConfinement::without_backend(mode);
        // Settings of git and programs of hooks are covered where they are when the container is made; what is
        // made later is not.
        let limits = match write_roots.is_empty() {
            true => Vec::new(),
            false => vec![
                SandboxLimit::HookProgramsWritable,
                SandboxLimit::GitConfigWritable,
            ],
        };
        Self {
            mode,
            files: confinement.files,
            network: confinement.network,
            backend,
            write_roots,
            limits,
            reason: None,
        }
    }

    /// The state of `mode` where nothing confines commands, for `reason`.
    pub fn without_backend(mode: SandboxMode, reason: SandboxReason) -> Self {
        let confinement = CallConfinement::without_backend(mode);
        Self {
            mode,
            files: confinement.files,
            network: confinement.network,
            backend: ConfinementBackend::None,
            write_roots: Vec::new(),
            limits: Vec::new(),
            reason: (mode != SandboxMode::Off).then_some(reason),
        }
    }

    /// Whether something that was asked for is not enforced.
    pub fn is_open(&self) -> bool {
        self.files == FilesConfinement::NotEnforced
            || self.network == NetworkConfinement::NotEnforced
    }
}

/// What confined one command (`tool_start.confinement`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallConfinement {
    pub files: FilesConfinement,
    pub network: NetworkConfinement,
}

impl CallConfinement {
    pub const OFF: Self = Self {
        files: FilesConfinement::Off,
        network: NetworkConfinement::Off,
    };

    pub fn without_backend(mode: SandboxMode) -> Self {
        match mode {
            SandboxMode::Off => Self::OFF,
            SandboxMode::Workspace => Self {
                files: FilesConfinement::NotEnforced,
                network: NetworkConfinement::NotEnforced,
            },
            SandboxMode::WorkspaceNetwork => Self {
                files: FilesConfinement::NotEnforced,
                network: NetworkConfinement::Allowed,
            },
            SandboxMode::Container | SandboxMode::App => Self {
                files: FilesConfinement::Delegated,
                network: NetworkConfinement::Delegated,
            },
            SandboxMode::ContainerNetwork => Self {
                files: FilesConfinement::Delegated,
                network: NetworkConfinement::Allowed,
            },
        }
    }
}

// ----- checkpoints and changed files -----

words! {
    CheckpointSource {
        Turn = "turn",
        Restore = "restore",
    }
}

words! {
    RecordedFiles {
        Available = "available",
        Partial = "partial",
        Unavailable = "unavailable",
    }
}

words! {
    /// What a restore brings back.
    RestoreScope {
        Files = "files",
        Conversation = "conversation",
        Both = "both",
    }
}

words! {
    /// Why a file is not recorded, or was not restored.
    RecordReason {
        TooManyFiles = "too_many_files",
        TooLarge = "too_large",
        TooSlow = "too_slow",
        DiskFull = "disk_full",
        GitFailed = "git_failed",
        ReadOnly = "read_only",
        /// The files belong to the session this one was copied from.
        Forked = "forked",
        Cleared = "cleared",
        /// The copy of its earlier content is not what was written.
        Damaged = "damaged",
        FolderMissing = "folder_missing",
        OutsideFolders = "outside_folders",
        Ignored = "ignored",
        Secret = "secret",
        NestedRepository = "nested_repository",
        SpecialFile = "special_file",
        Permission = "permission",
        Interrupted = "interrupted",
        /// The files are in the session's sandbox, not on this machine.
        Sandbox = "sandbox",
    }
}

words! {
    /// Why a restore left a file as it is: a [`RecordReason`], or one of the last two.
    LeftReason {
        TooManyFiles = "too_many_files",
        TooLarge = "too_large",
        TooSlow = "too_slow",
        DiskFull = "disk_full",
        GitFailed = "git_failed",
        ReadOnly = "read_only",
        Forked = "forked",
        Cleared = "cleared",
        /// The copy of its earlier content is not what was written.
        Damaged = "damaged",
        FolderMissing = "folder_missing",
        OutsideFolders = "outside_folders",
        Ignored = "ignored",
        Secret = "secret",
        NestedRepository = "nested_repository",
        SpecialFile = "special_file",
        Permission = "permission",
        Interrupted = "interrupted",
        Sandbox = "sandbox",
        /// Something else changed it since.
        Conflict = "conflict",
        /// It is not known who changed it.
        Uncertain = "uncertain",
    }
}

/// A path with the word that says why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathReason {
    pub path: String,
    pub reason: RecordReason,
}

/// A file a restore left as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftPath {
    pub path: String,
    pub reason: LeftReason,
}

/// A restore that a crash cut short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompleteRestore {
    pub checkpoint_id: String,
    pub restore: RestoreScope,
    pub include_command_changes: bool,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub checkpoint_id: String,
    pub number: u64,
    pub source: CheckpointSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub created_at: String,
    pub prompt_preview: String,
    pub changed_files: u64,
    pub files: RecordedFiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RecordReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_incomplete: Option<IncompleteRestore>,
    /// Of a restore that was cut short and then given up: the files it did not get to.
    pub interrupted: Vec<String>,
}

/// `session.checkpoints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoints {
    pub files: RecordedFiles,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RecordReason>,
    pub files_bytes: u64,
    /// Newest first.
    pub checkpoints: Vec<Checkpoint>,
}

/// `session.preview_checkpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    pub restore: RestoreScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
}

words! {
    RestoreAction {
        Restore = "restore",
        Delete = "delete",
        Recreate = "recreate",
        None = "none",
    }
}

words! {
    RestoreReadiness {
        Ready = "ready",
        Conflict = "conflict",
        Uncertain = "uncertain",
        NotRecorded = "not_recorded",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewedFile {
    pub path: String,
    pub folder: String,
    pub action: RestoreAction,
    pub state: RestoreReadiness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RecordReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewedConversation {
    pub turns: u64,
    pub from_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointPreview {
    pub checkpoint_id: String,
    pub restore: RestoreScope,
    pub files: Vec<PreviewedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<PreviewedConversation>,
    pub jobs_running: bool,
    /// What a restore would not cover.
    pub notes: Vec<String>,
}

/// `session.restore_checkpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreRequest {
    pub restore: RestoreScope,
    #[serde(default)]
    pub include_command_changes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredFiles {
    pub restored: Vec<String>,
    pub deleted: Vec<String>,
    pub left: Vec<LeftPath>,
    pub failed: Vec<PathReason>,
    /// How many there are of each, also where a list is cut.
    pub counts: RestoredCounts,
    /// The lists are cut: an event holds [`super::limits::RESTORED_PATHS`] of each.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredCounts {
    pub restored: u64,
    pub deleted: u64,
    pub left: u64,
    pub failed: u64,
}

/// The first and the last sequence of events a restore of the conversation hides.
pub type HiddenEvents = (u64, u64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoredConversation {
    pub turns: u64,
    /// The first event after the point the conversation went back to. It is shown again where the
    /// restore undid another one: `hidden` says what is not.
    pub from_sequence: u64,
    pub hidden: Vec<HiddenEvents>,
    /// The prompt the conversation now stands before.
    pub prompt: Vec<ContentPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRestored {
    pub checkpoint_id: String,
    pub restore: RestoreScope,
    pub undo_checkpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<RestoredFiles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<RestoredConversation>,
    pub head_moved: bool,
    /// What the restore did not cover, or gave up.
    pub notes: Vec<String>,
}

/// `session.clear_checkpoint_files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFilesCleared {
    pub checkpoints_cleared: u64,
    pub freed_bytes: u64,
}

/// `session.changes`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(default)]
    pub diff: bool,
}

words! {
    ChangeStatus {
        Added = "added",
        Modified = "modified",
        Deleted = "deleted",
    }
}

words! {
    /// Who changed a file.
    Attribution {
        Tool = "tool",
        Command = "command",
        Mixed = "mixed",
    }
}

words! {
    /// Why a diff is left out.
    DiffOmitted {
        TooLarge = "too_large",
        Binary = "binary",
        Cleared = "cleared",
        Secret = "secret",
        DiskFull = "disk_full",
        /// The copy of its earlier content is not what was written.
        Damaged = "damaged",
        Unreadable = "unreadable",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub folder: String,
    pub status: ChangeStatus,
    pub attribution: Attribution,
    /// The session, and nobody else, made the change.
    pub certain: bool,
    /// The file is still as the session left it.
    pub current: bool,
    pub binary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// A secret in the diff is masked: it cannot be applied.
    pub masked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_omitted: Option<DiffOmitted>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesSince {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionChanges {
    pub since: ChangesSince,
    pub files: Vec<ChangedFile>,
    pub not_recorded: Vec<PathReason>,
    pub truncated: bool,
}

// ----- the session itself -----

words! {
    TitleSource {
        Auto = "auto",
        User = "user",
    }
}

/// The start options of a session as they are in force. A load replaces the ones it names.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionSettings {
    /// Someone answers permission requests, questions and plans.
    #[serde(default)]
    pub interactive: bool,
    /// The limit for an unanswered request; none: no limit.
    #[serde(default)]
    pub answer_timeout_seconds: Option<f64>,
    /// A prompt that starts with `/name` runs a command.
    #[serde(default)]
    pub commands: bool,
    /// The user's and the project's settings files are read.
    #[serde(default)]
    pub settings_files: bool,
}

/// What a load may set anew; a member left out keeps the stored value.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SettingsChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_timeout_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_files: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_folders: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
}

/// The longest limit for an unanswered request: a year.
pub const MAX_ANSWER_TIMEOUT_SECONDS: f64 = 31_536_000.0;

impl SettingsChange {
    pub fn check(&self) -> Result<(), UiError> {
        let usable = self.answer_timeout_seconds.is_none_or(|seconds| {
            seconds.is_finite() && seconds > 0.0 && seconds <= MAX_ANSWER_TIMEOUT_SECONDS
        });
        if usable {
            return Ok(());
        }
        Err(UiError::invalid_argument(format!(
            "answer_timeout_seconds must be a number of seconds above 0 and at most \
             {MAX_ANSWER_TIMEOUT_SECONDS}"
        )))
    }

    pub fn apply(&self, settings: &mut SessionSettings) {
        if let Some(value) = self.interactive {
            settings.interactive = value;
        }
        if let Some(value) = self.answer_timeout_seconds {
            settings.answer_timeout_seconds = Some(value);
        }
        if let Some(value) = self.commands {
            settings.commands = value;
        }
        if let Some(value) = self.settings_files {
            settings.settings_files = value;
        }
    }
}

/// The open requests of a session: the payloads of their events.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PendingRequests {
    pub permissions: Vec<Value>,
    pub questions: Vec<Value>,
    pub plan: Option<Value>,
}

/// What a session used.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionUsage {
    /// Null when it is not known.
    pub input_tokens: Option<u64>,
    /// Null when it is not known.
    pub output_tokens: Option<u64>,
    /// Null when it is not known.
    pub cached_tokens: Option<u64>,
    /// Null when the price of a call was not known.
    pub session_cost_usd: Option<f64>,
    /// ish's own count for the next request.
    pub context_used: Option<u64>,
    /// `context_used` was estimated, not reported by the model (after a compaction).
    #[serde(default)]
    pub context_estimated: bool,
    pub context_window: Option<u64>,
}

words! {
    CommandRules {
        /// Commands are read and compared with the rules.
        Matched = "matched",
        /// ish does not read commands here: each is asked about.
        Asked = "asked",
    }
}

/// The start options of a session with the values in force (`info.options`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionsInForce {
    #[serde(flatten)]
    pub settings: SessionSettings,
    pub additional_folders: Vec<String>,
    pub sandbox: SandboxMode,
}

/// `session.info`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub title: Option<String>,
    pub title_source: Option<TitleSource>,
    pub mode: Mode,
    pub config: Vec<ConfigOption>,
    pub cwd: Option<String>,
    pub folders: Vec<WorkspaceFolder>,
    pub excluded: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_sequence: u64,
    pub hidden: Vec<HiddenEvents>,
    pub turn_running: bool,
    pub queue_held: bool,
    pub pending: PendingRequests,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<SessionPlan>,
    pub usage: SessionUsage,
    pub files_bytes: u64,
    pub outputs_bytes: u64,
    pub command_rules: CommandRules,
    pub sandbox: SandboxState,
    pub trust: Vec<FolderTrust>,
    pub options: OptionsInForce,
}

/// `session.list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedSession {
    pub session_id: String,
    pub cwd: Option<String>,
    pub folders: Vec<String>,
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPage {
    pub sessions: Vec<ListedSession>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `session.history`: the newest `limit` events before `before`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub events: Vec<super::CoreEvent>,
    /// Null when the page is empty.
    pub first_sequence: Option<u64>,
    pub has_more: bool,
}

/// `session.search`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

words! {
    MatchKind {
        Title = "title",
        Prompt = "prompt",
        Reply = "reply",
    }
}

/// A piece of the text found; `matches` are `[start, end]` character offsets into `text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    pub text: String,
    pub matches: Vec<[u64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    pub kind: MatchKind,
    pub snippet: Snippet,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub updated_at: String,
    pub matches: Vec<SearchMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPage {
    pub results: Vec<SearchResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Older sessions are still being added to the index.
    pub indexing: bool,
    /// The stored text was compared, not the index.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scanned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

words! {
    ForkedFiles {
        /// Both sessions work in the same folders.
        Unchanged = "unchanged",
        /// The new session has a sandbox of its own, which holds no file of the other one's.
        SandboxNotCopied = "sandbox_not_copied",
    }
}

/// `session.fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forked {
    pub session_id: String,
    pub title: Option<String>,
    pub files: ForkedFiles,
}

words! {
    CompactStatus {
        Completed = "completed",
        Failed = "failed",
        Cancelled = "cancelled",
    }
}

/// `session.compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compacted {
    pub compaction_id: String,
    pub status: CompactStatus,
    pub messages_before: u64,
    pub messages_after: u64,
    pub context_used_before: u64,
    pub context_used: u64,
}

/// `session.delete`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionDeleted {
    /// Background jobs of the session that may still run.
    pub jobs_not_ended: Vec<JobInfo>,
    /// What the user should know of files a restore had to give up.
    pub warnings: Vec<String>,
}

words! {
    JobState {
        Running = "running",
        Exited = "exited",
        /// Alive, from an earlier process of ish.
        Orphaned = "orphaned",
    }
}

/// `session.job_output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobOutputRequest {
    /// A byte of the job's log; a negative one counts from the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobOutput {
    pub text: String,
    pub position: u64,
    pub next_position: u64,
    /// Where the log now begins.
    pub first_available: u64,
    /// The job has ended and everything was read.
    pub end: bool,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

// ----- refusals -----

words! {
    /// `details.kind` of [`UiErrorCode::ItemNotFound`].
    ItemKind {
        Permission = "permission",
        QueuedMessage = "queued_message",
        Question = "question",
        Plan = "plan",
        Checkpoint = "checkpoint",
        Rule = "rule",
        Folder = "folder",
    }
}

/// The reason of an operation whose feature this build does not have yet.
pub const NOT_BUILT: &str = "not_built";

impl UiError {
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(UiErrorCode::InvalidArgument, message)
    }

    pub fn turn_running() -> Self {
        Self::new(
            UiErrorCode::TurnRunning,
            "a turn is already running in this session",
        )
    }

    /// An item that never was, or that was answered or removed.
    pub fn item_not_found(kind: ItemKind, id: &str) -> Self {
        Self::new(
            UiErrorCode::ItemNotFound,
            format!("no {} '{id}'", kind.as_str().replace('_', " ")),
        )
        .with_details(json!({"kind": kind, "id": id}))
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(UiErrorCode::Conflict, message)
    }

    /// The feature cannot work here, for `reason` (one word).
    pub fn unavailable(reason: &str, message: impl Into<String>) -> Self {
        Self::new(UiErrorCode::Unavailable, message).with_details(json!({"reason": reason}))
    }

    /// The server does not allow this to its clients; `option` would.
    pub fn forbidden(option: &str, message: impl Into<String>) -> Self {
        Self::new(UiErrorCode::Forbidden, message).with_details(json!({"option": option}))
    }

    pub fn not_built(operation: &str) -> Self {
        Self::unavailable(
            NOT_BUILT,
            format!("{operation} is not part of this build yet"),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_open_for_want_of_a_mount_namespace_are_named_with_what_helps() {
        use SandboxLimit::*;
        let all = SandboxLimit::ALL;
        let said = SandboxLimit::open_files(all).unwrap();
        for part in [
            "git's",
            "ish's settings",
            "database",
            "keys",
            "unprivileged_userns=0",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        let said = SandboxLimit::open_files(&[GitConfigWritable, FileMetadataWritable]).unwrap();
        assert!(said.contains("git's") && !said.contains("keys"), "{said}");
        // Open for another reason (a link, a new repository), which a namespace does not change; or nothing named.
        let others: Vec<_> = all
            .iter()
            .copied()
            .filter(|l| *l != FileMetadataWritable)
            .collect();
        assert_eq!(SandboxLimit::open_files(&others), None);
        assert_eq!(SandboxLimit::open_files(&[FileMetadataWritable]), None);
    }

    #[test]
    fn words_are_written_and_read_as_they_are_listed() {
        for limit in SandboxLimit::ALL {
            assert_eq!(json!(limit), json!(limit.as_str()));
            assert_eq!(SandboxLimit::parse(limit.as_str()), Some(*limit));
        }
        assert_eq!(json!(FilesConfinement::NotEnforced), json!("not_enforced"));
        assert_eq!(SandboxMode::parse("everything"), None);
    }

    #[test]
    fn a_load_replaces_the_options_it_names_and_keeps_the_others() {
        let mut settings = SessionSettings {
            interactive: true,
            answer_timeout_seconds: Some(5.0),
            ..Default::default()
        };
        let change: SettingsChange = serde_json::from_value(json!({"commands": true})).unwrap();
        change.apply(&mut settings);
        assert!(settings.interactive && settings.commands);
        assert_eq!(settings.answer_timeout_seconds, Some(5.0));
        for seconds in [0.0, -1.0, f64::INFINITY] {
            let change = SettingsChange {
                answer_timeout_seconds: Some(seconds),
                ..Default::default()
            };
            assert_eq!(
                change.check().unwrap_err().code,
                UiErrorCode::InvalidArgument
            );
        }
    }

    #[test]
    fn a_rule_has_only_the_members_of_its_kind() {
        let rule = Rule {
            rule_id: "r1".into(),
            effect: RuleEffect::Allow,
            scope: RuleScope::Session,
            kind: RuleKind::CommandPrefix,
            words: Some(vec!["cargo".into(), "test".into()]),
            command: None,
            folder: None,
            tool: None,
            server: None,
            cwd: None,
            unconfined: false,
            text: "commands starting with `cargo test`".into(),
            created_at: rfc3339(0),
        };
        let json = json!(rule);
        assert_eq!(
            json,
            json!({"rule_id": "r1", "effect": "allow", "scope": "session",
                   "kind": "command_prefix", "words": ["cargo", "test"],
                   "text": "commands starting with `cargo test`",
                   "created_at": "1970-01-01T00:00:00+00:00"})
        );
        assert_eq!(serde_json::from_value::<Rule>(json).unwrap(), rule);
    }

    #[test]
    fn refusals_name_what_a_client_needs() {
        let error = UiError::item_not_found(ItemKind::QueuedMessage, "m1");
        assert_eq!(error.details["kind"], "queued_message");
        assert_eq!(
            UiError::forbidden("allow_unconfined", "no").details["option"],
            "allow_unconfined"
        );
        assert_eq!(
            UiError::not_built("session.fork").details["reason"],
            "not_built"
        );
    }

    #[test]
    fn a_state_without_a_backend_says_so_only_when_confinement_was_asked_for() {
        let state = SandboxState::without_backend(SandboxMode::Workspace, SandboxReason::NoBackend);
        assert!(state.is_open());
        assert_eq!(json!(state)["reason"], "no_backend");
        let off = SandboxState::without_backend(SandboxMode::Off, SandboxReason::NoBackend);
        assert!(!off.is_open());
        assert_eq!(off.reason, None);
    }
}

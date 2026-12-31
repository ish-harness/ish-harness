use async_trait::async_trait;
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolExecutionMetadata {
    pub read_only: bool,
    pub mutates: bool,
    pub parallel_safe: Option<bool>,
}

/// Normalize descriptor-based tool flags shared by language SDK adapters.
/// This preserves the established SDK descriptor default (read-only) and the
/// `mutates`-only shorthand while keeping explicit flags independent.
pub fn normalize_tool_execution_metadata(
    descriptor: &serde_json::Value,
) -> Result<ToolExecutionMetadata, String> {
    fn flag(descriptor: &serde_json::Value, key: &str) -> Result<Option<bool>, String> {
        match descriptor.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(format!("{key} must be a boolean or None")),
        }
    }
    let read_only = flag(descriptor, "read_only")?;
    let mutates = flag(descriptor, "mutates")?;
    let parallel_safe = flag(descriptor, "parallel_safe")?;
    let read_only = read_only.unwrap_or_else(|| mutates.map(|value| !value).unwrap_or(true));
    Ok(ToolExecutionMetadata {
        read_only,
        mutates: mutates.unwrap_or(!read_only),
        parallel_safe,
    })
}

/// Whether a descriptor declares its tool read-only: `read_only: true` and not also `mutates: true`. The one
/// rule wherever read-only mode decides about a tool. `mutates: false` alone is no such declaration, and
/// neither is a descriptor that says nothing. The declaration is the host's promise: ish cannot see inside
/// the tool.
pub fn declared_read_only(descriptor: &serde_json::Value) -> bool {
    let flag = |key: &str| descriptor.get(key).and_then(serde_json::Value::as_bool);
    flag("read_only") == Some(true) && flag("mutates") != Some(true)
}

/// Shared secret-input classification for tool argument paths.
pub fn accepts_secret_at_path(
    secret_input_paths: &[String],
    schema: Option<&serde_json::Value>,
    path: &str,
) -> bool {
    let normalized = path.trim_start_matches("$.");
    if secret_input_paths.iter().any(|configured| {
        configured.trim_start_matches("$.") == normalized || configured == "*" || configured == path
    }) {
        return true;
    }
    let mut parameters = schema;
    if let Some(value) = parameters.and_then(|schema| schema.get("function")) {
        parameters = value.get("parameters");
    }
    let Some(parameters) = parameters else {
        return false;
    };
    let property_schema = schema_for_argument_path(parameters, normalized);
    if property_schema
        .and_then(|property| property.get("x-ish-secret-input"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return true;
    }
    match property_schema {
        Some(property) => match takes_text(property) {
            Some(false) => false,
            typed => takes_a_secret(normalized, typed == Some(true)),
        },
        None => takes_a_secret(normalized, false),
    }
}

/// Whether a schema says that a value is text; `None` when it does not say what the value is.
pub(crate) fn takes_text(schema: &serde_json::Value) -> Option<bool> {
    let string = |name: &serde_json::Value| name.as_str() == Some("string");
    match schema.get("type") {
        Some(serde_json::Value::Array(names)) => Some(names.iter().any(string)),
        Some(name) => Some(string(name)),
        None => {
            let branches = schema.get("anyOf").or_else(|| schema.get("oneOf"))?;
            let branches = branches.as_array()?;
            Some(
                branches
                    .iter()
                    .any(|branch| takes_text(branch) != Some(false)),
            )
        }
    }
}

/// Whether the name of a parameter or argument says that it takes a secret. A secret is put where this
/// says so, so it goes by what the name ends in, its words split at `_`, `-` and the humps:
///
/// - `secret(s)`, `password(s)`, `passwd`, `passphrase`, `pwd`, `credential(s)`, `jwt`, `cookie(s)`, `auth`,
///   `authorization`, and `header` after one of the last two;
/// - `token`, unless the word right before it makes it a count or a position ([`COUNT_OR_POSITION`]);
/// - `key` or `keys` right after a kind of secret key ([`KEY_KINDS`]).
///
/// So `api_key`, `apiKeys`, `accessToken`, `ssh_key` and `client_secret` do, and `keywords`, `author`,
/// `tokens`, `token_count`, `page_token`, `sort_key` and `primary_key` do not. Of a path the last part
/// decides, and the one before it only when the last is a plain word for the content (`value`, `text`,
/// `data`, `content`): `auth.value` does, `auth.username` does not. Only what takes text takes a secret;
/// for a name whose type is not known (`typed` false), a word such as `require` or `show` before the last
/// makes it a flag. The one rule for argument paths and for the schema read off a function's signature.
/// What is hidden from a text goes by wider rules of its own.
pub(crate) fn takes_a_secret(name: &str, typed: bool) -> bool {
    let parts = name.split(['.', '[', ']']).map(words);
    for words in parts.rev().filter(|words| !words.is_empty()) {
        if names_a_secret(&words, typed) {
            return true;
        }
        if words.len() != 1 || !CONTENT_WORDS.contains(&words[0].as_str()) {
            break;
        }
    }
    false
}

/// [`takes_a_secret`] for the words of one name.
fn names_a_secret(words: &[String], typed: bool) -> bool {
    let Some((last, before)) = words.split_last() else {
        return false;
    };
    if !typed
        && before
            .iter()
            .any(|word| FLAG_WORDS.contains(&word.as_str()))
    {
        return false;
    }
    let previous = before.last().map(String::as_str);
    match last.as_str() {
        "token" => !previous.is_some_and(|word| COUNT_OR_POSITION.contains(&word)),
        "key" | "keys" => previous.is_some_and(|word| KEY_KINDS.contains(&word)),
        "phrase" => previous == Some("pass"),
        "header" => matches!(previous, Some("auth" | "authorization")),
        last => SECRET_ENDS.contains(&last),
    }
}

/// The last parts of a path that only say "what is in it".
const CONTENT_WORDS: [&str; 4] = ["value", "text", "data", "content"];

/// The words that make a name without a type a flag.
const FLAG_WORDS: [&str; 12] = [
    "require", "requires", "show", "is", "has", "use", "enable", "disable", "skip", "include",
    "with", "allow",
];

/// The words before `token` that make it a count or a position.
const COUNT_OR_POSITION: [&str; 23] = [
    "max",
    "min",
    "num",
    "count",
    "page",
    "next",
    "continuation",
    "cursor",
    "pagination",
    "sync",
    "resume",
    "stop",
    "start",
    "end",
    "eos",
    "bos",
    "pad",
    "sep",
    "mask",
    "unk",
    "special",
    "first",
    "last",
];

/// The words before `key` that make it a secret one.
const KEY_KINDS: [&str; 18] = [
    "api",
    "access",
    "secret",
    "private",
    "auth",
    "signing",
    "encryption",
    "client",
    "ssh",
    "account",
    "consumer",
    "hmac",
    "deploy",
    "license",
    "storage",
    "shared",
    "master",
    "service",
];

/// The last words that alone say a secret, also those written together.
const SECRET_ENDS: [&str; 35] = [
    "pwd",
    "jwt",
    "cookie",
    "cookies",
    "authheader",
    "authorizationheader",
    "secret",
    "secrets",
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "credential",
    "credentials",
    "auth",
    "authorization",
    "apikey",
    "apikeys",
    "accesskey",
    "secretkey",
    "privatekey",
    "authkey",
    "signingkey",
    "encryptionkey",
    "clientkey",
    "secretaccesskey",
    "accesstoken",
    "authtoken",
    "apitoken",
    "bearertoken",
    "refreshtoken",
    "sessiontoken",
    "apisecret",
    "apipassword",
    "clientsecret",
];

/// The words of a name, in lower case: parts between anything that is no letter (`api_key`, `items[0].key`)
/// and at the humps (`apiKey`, `APIKey`).
fn words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = vec![String::new()];
    for (at, c) in chars.iter().enumerate() {
        let before = at.checked_sub(1).map(|at| chars[at]);
        let hump = c.is_uppercase()
            && before.is_some_and(|before| {
                before.is_lowercase()
                    || before.is_uppercase() && chars.get(at + 1).is_some_and(|c| c.is_lowercase())
            });
        if hump || !c.is_alphabetic() {
            words.push(String::new());
        }
        if c.is_alphabetic() {
            words
                .last_mut()
                .expect("there is one")
                .extend(c.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

pub fn find_secret_marker_path(value: &serde_json::Value, path: &str) -> Option<(String, String)> {
    match value {
        serde_json::Value::String(value) => {
            let start = value.find("[SECRET:")?;
            let tail = &value[start..];
            let end = tail.find(']').map(|index| index + 1).unwrap_or(tail.len());
            Some((path.to_string(), tail[..end].to_string()))
        }
        serde_json::Value::Object(map) => map.iter().find_map(|(key, value)| {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            find_secret_marker_path(value, &child_path)
        }),
        serde_json::Value::Array(values) => values
            .iter()
            .enumerate()
            .find_map(|(index, value)| find_secret_marker_path(value, &format!("{path}[{index}]"))),
        _ => None,
    }
}

/// Follow a dotted object path (including numeric array indices) through a
/// JSON Schema parameter definition. Secret annotations belong to the leaf
/// value, so nested fields such as `credentials.token` and `items[0].key`
/// must be checked at their actual schema node.
pub fn schema_for_argument_path<'a>(
    mut schema: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut chars = path.char_indices().peekable();
    let mut segment_start = 0;
    while let Some((index, ch)) = chars.next() {
        match ch {
            '.' => {
                if index > segment_start {
                    let key = &path[segment_start..index];
                    schema = schema.get("properties")?.get(key)?;
                }
                segment_start = index + ch.len_utf8();
            }
            '[' => {
                if index > segment_start {
                    let key = &path[segment_start..index];
                    schema = schema.get("properties")?.get(key)?;
                }
                let (close_index, close) = chars.find(|(_, candidate)| *candidate == ']')?;
                if close_index <= index + 1
                    || !path[index + 1..close_index]
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                schema = schema.get("items")?;
                segment_start = close_index + close.len_utf8();
            }
            _ => {}
        }
    }
    if segment_start < path.len() {
        schema = schema.get("properties")?.get(&path[segment_start..])?;
    }
    Some(schema)
}

/// Per-call state carried between the Rust runner's lifecycle phases.
/// `arguments` remains the JSON view used by default backends; host adapters
/// may retain the corresponding non-JSON values behind `adapter_token`.
#[derive(Clone, Debug)]
pub struct PreparedToolInvocation {
    pub arguments: serde_json::Value,
    pub adapter_token: Option<String>,
}

/// Per-call context for Rust-owned composite tools. Ordinary adapters keep
/// their existing contracts through `ToolBackend`'s default implementation.
pub struct ToolCallContext<'a> {
    pub source_data: Option<&'a HashMap<String, String>>,
    pub cancellation: Option<&'a CancellationToken>,
    pub trace_id: Option<&'a str>,
    pub parent_span_id: Option<&'a str>,
}

/// What a command another host ran for a tool left (see
/// [`ToolBackend::delegated_command_result`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DelegatedCommandOutcome {
    /// The output the host kept (stdout and stderr together).
    pub output: String,
    /// The exit code; `None` when the command was stopped or the host gave none.
    pub exit_code: Option<i64>,
    /// The signal that ended the command (someone stopped it, or it crashed), as the host names it.
    pub signal: Option<String>,
    /// The command was stopped after this many seconds.
    pub timed_out_after: Option<f64>,
    /// The host kept only the end of a longer output.
    pub truncated_by_host: bool,
    /// How long the call took, in seconds.
    pub took_seconds: f64,
}

/// A tool result as typed parts plus what the tool left on disk. `raw_output_path` names the file
/// holding every byte of the uncapped output when the tool wrote one (a capped `bash` or search
/// result, and every `bash` call); `truncated` says the parts' text is a cut of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutput {
    pub parts: Vec<crate::types::MessagePart>,
    pub raw_output_path: Option<std::path::PathBuf>,
    pub truncated: bool,
    /// Characters of the inline view the cut left out (0 when not truncated).
    pub omitted_chars: u64,
    /// Size of the raw output file in bytes (0 without one).
    pub raw_bytes: u64,
    /// Warnings the call raised (stable code, message); the run reports each as a `warning` event
    /// and in its result.
    pub warnings: Vec<ToolWarning>,
}

/// The most characters of a tool's text result the model gets ([`ToolBackend::result_limit`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResultLimit {
    /// The tool cuts or pages its own results: the run leaves them as they are.
    #[default]
    Own,
    /// The run's setting (`max_tool_result_chars`).
    Run,
    /// This many characters; 0 is no limit.
    Chars(usize),
}

/// A warning raised by a tool call: a stable `code` and a human-readable `message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolWarning {
    pub code: String,
    pub message: String,
}

impl ToolOutput {
    /// One text part, no raw-output file.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            parts: vec![crate::types::MessagePart::text(text)],
            ..Default::default()
        }
    }

    /// These parts, no raw-output file.
    pub fn from_parts(parts: Vec<crate::types::MessagePart>) -> Self {
        Self {
            parts,
            ..Default::default()
        }
    }
}

#[async_trait]
pub trait ToolBackend: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    async fn call(&self, arguments: serde_json::Value) -> Result<String, String>;
    /// Invoke this tool with a typed failure classification. Existing backends
    /// keep implementing `call`, whose failures the model reads; a tool that can end the run
    /// overrides this.
    async fn call_classified(&self, arguments: serde_json::Value) -> Result<String, ToolCallError> {
        self.call(arguments)
            .await
            .map_err(ToolCallError::from_legacy)
    }
    /// Invoke a tool with the runner's current portable source register.
    /// Most tools do not need run context; delegation tools use it to scope
    /// data passed to child runs without routing that data through a host
    /// callback or re-entering the C ABI.
    async fn call_with_source_data(
        &self,
        arguments: serde_json::Value,
        _source_data: &HashMap<String, String>,
    ) -> Result<String, ToolCallError> {
        self.call_classified(arguments).await
    }
    /// Invoke with source data and cooperative cancellation context. Composite
    /// tools can pass the same cancellation request into nested runners.
    async fn call_with_runtime_context(
        &self,
        arguments: serde_json::Value,
        context: ToolCallContext<'_>,
    ) -> Result<String, ToolCallError> {
        if let Some(source_data) = context.source_data {
            self.call_with_source_data(arguments, source_data).await
        } else {
            self.call_classified(arguments).await
        }
    }
    /// Invoke with runtime context and return the result as typed parts (text and images). The
    /// default wraps the text result of [`ToolBackend::call_with_runtime_context`] in one text
    /// part; a tool that returns images (the built-in `read` on an image file) overrides this and
    /// returns its text through `call` too.
    async fn call_parts(
        &self,
        arguments: serde_json::Value,
        context: ToolCallContext<'_>,
    ) -> Result<ToolOutput, ToolCallError> {
        self.call_with_runtime_context(arguments, context)
            .await
            .map(ToolOutput::text)
    }
    /// Opt in to Rust-owned preparation/before-hook/callback ordering. The
    /// default keeps existing backends on the original single-call contract.
    fn uses_staged_invocation(&self) -> bool {
        false
    }
    async fn prepare_invocation(
        &self,
        arguments: serde_json::Value,
    ) -> Result<PreparedToolInvocation, ToolCallError> {
        Ok(PreparedToolInvocation {
            arguments,
            adapter_token: None,
        })
    }
    /// Resolve host-only handles and normalize host values after preparation,
    /// before user before-hooks observe the invocation.
    async fn normalize_invocation(
        &self,
        _invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        Ok(())
    }
    async fn before_invocation(
        &self,
        _invocation: &PreparedToolInvocation,
    ) -> Result<(), ToolCallError> {
        Ok(())
    }
    async fn invoke_prepared(
        &self,
        invocation: &PreparedToolInvocation,
    ) -> Result<String, ToolCallError> {
        self.call_classified(invocation.arguments.clone()).await
    }
    /// Run host after-hooks and transforms after the callback has completed.
    /// Backends without a separate host lifecycle phase keep the callback output.
    async fn after_invocation(
        &self,
        _invocation: &PreparedToolInvocation,
        output: String,
    ) -> Result<String, ToolCallError> {
        Ok(output)
    }
    async fn discard_invocation(&self, _invocation: &PreparedToolInvocation) {}
    /// Commit or discard adapter-owned source publication after Rust has
    /// checked the final tool observation. Host adapters may stage their
    /// source value during `call`; they must not publish it before this point.
    async fn finish_tool_output(&self, _publish: bool) -> Result<(), String> {
        Ok(())
    }
    /// Whether cancelling the runner may interrupt an in-flight call. Backends
    /// that can perform non-idempotent host work should return `false`; the
    /// runner then waits for the callback to finish before observing cancel.
    fn cancellation_interrupts_in_flight(&self) -> bool {
        true
    }
    fn secret_input_paths(&self) -> Vec<String> {
        Vec::new()
    }
    /// For a host that carries out this call itself (an ACP client's `fs/*` and `terminal/*`
    /// methods): the absolute path `path` (a file, or a command's folder) names under the tool's
    /// own path rule, or `Err` when the rule refuses it. `None`: the tool has no such rule, and its calls are never
    /// handed to another host.
    fn delegable_path(&self, _path: &str) -> Option<Result<std::path::PathBuf, String>> {
        None
    }
    /// The folder this tool works in, when it reads or changes files on this machine. A call of
    /// such a tool that names no file ([`Self::written_file`]) is recorded as a command: the
    /// folder is looked through before and after it, and what changed is not certainly its doing.
    fn workspace(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// The one file a call with these arguments writes, under the tool's own path rule. `None`:
    /// the tool may change any file, or none.
    fn written_file(&self, _arguments: &serde_json::Value) -> Option<std::path::PathBuf> {
        None
    }
    /// For a host that runs this tool's command itself (an ACP client's terminal): the timeout,
    /// in seconds, the tool's own rule gives a call that asked for `requested` (its default when
    /// `None`), or `Err` for a timeout the rule refuses. `None`: the tool has no command rule,
    /// and its commands are never handed to another host.
    fn delegated_command_timeout(&self, _requested: Option<f64>) -> Option<Result<f64, String>> {
        None
    }
    /// The result the tool's own rule makes of a command another host ran for it: the output
    /// capped and stored as one of its own calls', with the same notes. `None`: no command rule.
    fn delegated_command_result(
        &self,
        _outcome: &DelegatedCommandOutcome,
    ) -> Option<Result<String, String>> {
        None
    }
    fn schema_json(&self) -> Option<serde_json::Value> {
        None
    }
    fn openai_schema_json(&self) -> Option<serde_json::Value> {
        self.schema_json().map(|schema| serde_json::json!({"type":"function","function":{"name":self.name(),"description":self.description(),"parameters":schema}}))
    }
    fn exposed_to_model(&self) -> bool {
        true
    }
    /// The entity type the runner's lifecycle events report for a call of this tool: `Tool`,
    /// or `Workflow` for an agent-callable workflow (agent.run `workflows`).
    fn lifecycle_entity(&self) -> crate::interceptors::LifecycleEntity {
        crate::interceptors::LifecycleEntity::Tool
    }
    /// Whether this tool is currently available in the agent's execution
    /// context. Unlike `exposed_to_model`, availability is dynamic (for
    /// example, a tool bundled with a skill becomes available only while
    /// that skill is active). The runner checks this both when building the
    /// model tool list and before executing a returned tool call.
    fn available_to_model(&self) -> bool {
        true
    }
    /// Whether a call passes the gate of its session by itself (`false`: it is asked for where the call starts).
    fn gated(&self) -> bool {
        false
    }
    /// Why the mode of the session hides the tool now: what the model reads when it calls it
    /// nevertheless. `None`: the mode does not hide it.
    fn hidden_by_mode(&self) -> Option<String> {
        None
    }
    /// Declares who owns opaque handle resolution for this tool.
    ///
    /// `Core` means ISH resolves portable `$SOURCE_DATA`/`$DATA` references
    /// before calling the backend. `HostAdapter` means the adapter needs the
    /// original markers to perform host-specific dereferencing and identity
    /// conversion. The runner still validates portable handle access policy
    /// before either mode crosses the tool boundary. The default maps the
    /// legacy `raw_handles()` hook so existing tool backends keep their current
    /// behavior.
    fn handle_resolution_mode(&self) -> ToolHandleResolutionMode {
        if self.raw_handles() {
            ToolHandleResolutionMode::HostAdapter
        } else {
            ToolHandleResolutionMode::Core
        }
    }
    /// Legacy compatibility hook. Prefer `handle_resolution_mode()` for new
    /// tool backends because it documents which side owns handle resolution.
    fn raw_handles(&self) -> bool {
        false
    }
    /// Whether multiple calls to this tool may be executed concurrently.
    /// Defaults to false so side-effecting tools keep their ordered behavior.
    fn read_only(&self) -> bool {
        false
    }
    /// Whether this tool performs side-effects or mutations.
    /// By default, any tool that is not read_only is considered mutating.
    fn mutates(&self) -> bool {
        !self.read_only()
    }
    /// Whether the tool is declared read-only ([`declared_read_only`]), which is what a session's modes go
    /// by. A tool built from a descriptor answers for the descriptor: `read_only` is also true for one that
    /// says nothing.
    fn declared_read_only(&self) -> bool {
        self.read_only() && !self.mutates()
    }
    /// One of the tools ish builds itself, so its name says what it does.
    fn own_tool(&self) -> bool {
        false
    }
    /// What confines the commands of a tool whose sandbox has confinement of its own, whatever its session says.
    fn own_confinement(&self) -> Option<crate::events::CallConfinement> {
        None
    }
    /// Whether a call may use every spelling of a parameter ish knows
    /// ([`crate::tool_arguments::OWN_SPELLINGS`]). A host's function and an MCP server's tool get
    /// only the common ones.
    fn takes_every_spelling(&self) -> bool {
        self.own_tool()
    }
    /// Whether ish gave the tool its name, so that the name tells the tool's kind. An operation an application
    /// mounts under a name of its choice is one of ish's tools ([`own_tool`](Self::own_tool)) without that.
    fn named_by_ish(&self) -> bool {
        self.own_tool()
    }
    /// Whether this tool runs a function of the host application, and then whether the application
    /// declared it read-only. A session goes by that declaration alone: the name of a host's
    /// function says nothing about what it does. `None`: not a host function.
    fn host_function(&self) -> Option<bool> {
        None
    }
    /// Whether host-side work for multiple invocations may overlap. This is
    /// separate from logical read-only status: adapters with thread-affine or
    /// otherwise non-parallel-safe callbacks can opt out. Existing backends
    /// inherit `read_only` behavior.
    fn parallel_safe(&self) -> bool {
        self.read_only()
    }
    /// Whether a call hands work to a run the core does not control (a subagent the host runs), so
    /// that no declaration of this tool says what the call may change.
    fn hands_off_work(&self) -> bool {
        false
    }
    /// Asked before the application's policy handler sees the arguments of call `call_id`: whether
    /// the call may still run. One that may not is not put to the handler; the tool refuses it
    /// when it is called.
    async fn before_policy(&self, _call_id: &str, _arguments: &serde_json::Value) -> bool {
        true
    }
    /// The tool that reads what this one stores when its result is cut for the model, under the name the
    /// omission marker gives. An agent that has this tool needs it, whatever its tool list says. `None`: this
    /// tool stores nothing, or can read it itself.
    fn output_reader(&self) -> Option<std::sync::Arc<dyn ToolBackend>> {
        None
    }
    /// How much of a result the model gets at most. The run cuts a longer one and keeps it whole.
    fn result_limit(&self) -> ResultLimit {
        ResultLimit::Own
    }
    /// Return the tool result as the agent's final answer without another model call.
    fn return_direct(&self) -> bool {
        false
    }
    fn requires_approval(&self) -> Result<bool, String> {
        Ok(false)
    }
    fn approval_granted(&self) -> bool {
        false
    }
    fn approval_granted_for(&self, _arguments: &serde_json::Value) -> bool {
        self.approval_granted()
    }
    fn accepts_secret_at_path(&self, path: &str) -> bool {
        accepts_secret_at_path(
            &self.secret_input_paths(),
            self.schema_json().as_ref(),
            path,
        )
    }

    fn is_unfoldable(&self) -> bool {
        self.schema_json()
            .is_some_and(|schema| schema_marks_unfoldable(&schema))
    }

    fn unfold_strategy(&self) -> Option<String> {
        self.schema_json()
            .and_then(|schema| schema_unfold_strategy(&schema))
    }
}

/// Whether a tool's parameter schema carries the ISH-private `x-ish-unfoldable: true` marker, on the
/// schema itself or on one of its top-level properties. Tool adapters whose descriptor leaves
/// `unfoldable` unset fall back to this; the marker is stripped before a schema reaches a provider.
pub fn schema_marks_unfoldable(schema: &serde_json::Value) -> bool {
    let marked = |value: &serde_json::Value| {
        value.get("x-ish-unfoldable").and_then(|v| v.as_bool()) == Some(true)
    };
    marked(schema)
        || schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some_and(|props| props.values().any(marked))
}

/// The schema's `x-ish-unfold-strategy` marker, if any.
pub fn schema_unfold_strategy(schema: &serde_json::Value) -> Option<String> {
    schema
        .get("x-ish-unfold-strategy")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Owner of host-specific identity conversion for a tool invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolHandleResolutionMode {
    /// Resolve portable handles in the ISH core before tool invocation.
    #[default]
    Core,
    /// Preserve markers for host-specific dereferencing by the adapter.
    /// Rust still performs portable access-policy checks before invocation.
    HostAdapter,
}

/// Classification used by the runner to decide whether a tool failure is safe
/// to return to the model for recovery or must abort the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallError {
    Recoverable(String),
    /// A recoverable failure whose text is already formatted as a model
    /// observation and must not receive the runner's generic tool prefix.
    RecoverableObservation(String),
    Fatal(String),
    /// The cancel of the run kept the call from starting: nothing of the tool ran. A state of its own, because a tool that
    /// ran can fail with any text.
    NotStarted(String),
}

/// How the text of a failure starts that ended a run because its sandbox cannot be used.
const SANDBOX_UNAVAILABLE: &str = "Sandbox unavailable: ";

impl ToolCallError {
    /// The sandbox the tool works in cannot be used. The run ends: a model cannot repair it, and nothing runs
    /// anywhere else instead.
    pub fn sandbox_unavailable(message: impl std::fmt::Display) -> Self {
        Self::Fatal(format!("{SANDBOX_UNAVAILABLE}{message}"))
    }

    /// The call was cancelled. The run ends with `stream_cancelled`: a cancelled call is never an answer for the model.
    pub fn cancelled(message: impl std::fmt::Display) -> Self {
        Self::Fatal(format!("StreamCancelled: {message}"))
    }

    /// Why the sandbox cannot be used, when the fatal failure `text` says that.
    pub fn sandbox_unavailable_reason(text: &str) -> Option<&str> {
        text.strip_prefix(SANDBOX_UNAVAILABLE)
    }

    /// A failure a backend reports as text: the model reads it, whatever it says. A failure that ends
    /// the run is returned as [`Self::Fatal`] by the tool's typed calls, where the error is made.
    pub fn from_legacy(message: String) -> Self {
        // The model sees it: it names no failed host callback.
        Self::Recoverable(crate::callback_failure::strip_owned(message))
    }

    /// The failure's text.
    pub fn into_message(self) -> String {
        match self {
            Self::Recoverable(message)
            | Self::RecoverableObservation(message)
            | Self::Fatal(message)
            | Self::NotStarted(message) => message,
        }
    }

    /// A recoverable failure without callback failure markers (the model sees its text, so it
    /// names no failed host callback); a fatal failure unchanged.
    pub fn strip_recoverable(self) -> Self {
        match self {
            Self::Recoverable(message) => {
                Self::Recoverable(crate::callback_failure::strip_owned(message))
            }
            Self::RecoverableObservation(message) => {
                Self::RecoverableObservation(crate::callback_failure::strip_owned(message))
            }
            Self::Fatal(message) => Self::Fatal(message),
            Self::NotStarted(message) => Self::NotStarted(message),
        }
    }
}

#[cfg(test)]
mod execution_metadata_tests {
    use super::normalize_tool_execution_metadata;
    use serde_json::json;

    #[test]
    fn descriptor_metadata_preserves_read_only_default_and_mutates_shorthand() {
        assert_eq!(
            normalize_tool_execution_metadata(&json!({})).unwrap(),
            super::ToolExecutionMetadata {
                read_only: true,
                mutates: false,
                parallel_safe: None,
            }
        );
        assert_eq!(
            normalize_tool_execution_metadata(&json!({"mutates": true})).unwrap(),
            super::ToolExecutionMetadata {
                read_only: false,
                mutates: true,
                parallel_safe: None,
            }
        );
        assert_eq!(
            normalize_tool_execution_metadata(&json!({"read_only": true, "mutates": true}))
                .unwrap(),
            super::ToolExecutionMetadata {
                read_only: true,
                mutates: true,
                parallel_safe: None,
            }
        );
    }

    #[test]
    fn only_read_only_without_mutates_declares_a_tool_read_only() {
        for (descriptor, declared) in [
            (json!({"read_only": true}), true),
            (json!({"read_only": true, "mutates": false}), true),
            (json!({"read_only": true, "mutates": null}), true),
            (json!({"read_only": true, "mutates": true}), false),
            (json!({"mutates": false}), false),
            (json!({"read_only": null, "mutates": false}), false),
            (json!({"read_only": false, "mutates": false}), false),
            (json!({"name": "x"}), false),
            // MCP's annotations are translated where a server's listing is read
            (json!({"annotations": {"readOnlyHint": true}}), false),
        ] {
            assert_eq!(
                super::declared_read_only(&descriptor),
                declared,
                "{descriptor}"
            );
        }
    }

    #[test]
    fn descriptor_metadata_rejects_non_boolean_flags() {
        for descriptor in [
            json!({"read_only": "false"}),
            json!({"mutates": 1}),
            json!({"parallel_safe": []}),
        ] {
            assert!(normalize_tool_execution_metadata(&descriptor)
                .unwrap_err()
                .contains("must be a boolean or None"));
        }
    }
}

#[cfg(test)]
mod secret_word_tests {
    use super::accepts_secret_at_path;

    #[test]
    fn only_what_takes_text_takes_a_secret() {
        let of = |kind: &str| {
            let schema = serde_json::json!({"type":"object","properties":{
                "show_password":{"type":kind}, "api_key":{"type":kind}
            }});
            ["show_password", "api_key"]
                .map(|name| accepts_secret_at_path(&[], Some(&schema), name))
        };
        assert_eq!(of("string"), [true, true]);
        for kind in ["boolean", "integer", "number", "array"] {
            assert_eq!(of(kind), [false, false], "{kind}");
        }
    }

    #[test]
    fn a_name_takes_a_secret_by_what_it_ends_in() {
        let schema = serde_json::json!({"type":"object"});
        for path in [
            "keywords",
            "author",
            "monkey",
            "tokenizer",
            "max_tokens",
            "keyboard.layout",
            "secretary",
            "key",
            "tokens",
            "token_count",
            "max_token",
            "page_token",
            "nextPageToken",
            "pagination_token",
            "sync_token",
            "resume_token",
            "stop_token",
            "start_token",
            "end_token",
            "eos_token",
            "bos_token",
            "pad_token",
            "sep_token",
            "mask_token",
            "unk_token",
            "special_token",
            "first_token",
            "last_token",
            "require_auth",
            "skip_auth",
            "show_password",
            "is_secret",
            "has_password",
            "use_auth",
            "enable_auth",
            "include_secrets",
            "with_credentials",
            "secret.name",
            "auth.username",
            "credentials.user",
            "credentials.region",
            "request_header",
            "sort_key",
            "idempotency_key",
            "primary_key",
            "api_key_id",
            "secret_name",
        ] {
            assert!(!accepts_secret_at_path(&[], Some(&schema), path), "{path}");
        }
        for path in [
            "end_user_token",
            "end_user_access_token",
            "first_party_auth_token",
            "last_login_token",
            "api_key",
            "api_keys",
            "accessToken",
            "passwd",
            "pass_phrase",
            "signingKey",
            "apiKey",
            "APIKey",
            "apikey",
            "x-api-key",
            "$.auth.value",
            "headers.Authorization",
            "items[0].token",
            "password2",
            "client_secret",
            "credentials.value",
            "password.value.text",
            "ssh_key",
            "account_key",
            "consumer_key",
            "hmac_key",
            "deploy_key",
            "license_key",
            "storage_key",
            "shared_key",
            "master_key",
            "serviceKey",
            "db_pwd",
            "jwt",
            "cookie",
            "session_cookies",
            "auth_header",
            "authorizationHeader",
        ] {
            assert!(accepts_secret_at_path(&[], Some(&schema), path), "{path}");
        }
    }
}

//! Operations that plan in Rust, call named host handlers, and complete in Rust.
//!
//! `mcp.server.handle` and `a2a.message.send` each used to be a loop that every
//! SDK wrote by hand (dispatch, look up a handler, call it, complete the result). They now live
//! here once. The host supplies only handlers, through the [`HostCall`] trait: the C ABI entry
//! point `ish_ffi_call_with_handlers` implements it over a tool-shaped callback
//! `(handler_name, args_json) -> result_json`.
//!
//! Payload convention (shared with `ish_ffi_workflow_graph_run` and the agent entry points): the
//! optional `registered_handlers` array lists the handler names the host can service. When it is
//! present, Rust fails (or, for an MCP callback, reports a callback error) by itself for any
//! other name and never calls the host. When it is absent the host is asked for every name.
//!
//! Called without a host (plain `ish_invoke_json`), an operation still answers everything that
//! needs no handler, such as MCP `initialize`, `tools/list` and parse errors, and fails with a
//! clear error when a handler is required.

use super::handles::UniversalHandleRegistry;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

/// A host that can run a named handler with JSON arguments and return a JSON result.
/// An `Err` is the handler's own failure text.
pub(crate) trait HostCall: Sync {
    fn call(&self, name: &str, args: &Value) -> Result<Value, String>;

    /// `call` for work that `cancel` can abandon (one async fleet job). A host that can stop
    /// waiting for a single request (a completion host) overrides it; the default ignores `cancel`.
    fn call_cancelable(
        &self,
        name: &str,
        args: &Value,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Value, String> {
        self.call(name, args)
    }

    /// [`Self::call_cancelable`] for one async fleet job: when `cancel` fires the host is told, and
    /// Rust still waits for the host's handler to return, so a fleet that joins its job threads
    /// knows every handler has finished. The default is [`Self::call_cancelable`].
    fn call_cancelable_awaited(
        &self,
        name: &str,
        args: &Value,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Value, String> {
        self.call_cancelable(name, args, cancel)
    }

    /// `call` bounded by `deadline`, timed by Rust alone: a host that can abandon one call (the
    /// agent HTTP server's request host) cancels it once `deadline` passes and fails with
    /// `deadline_error`, so whether a failure is the deadline never depends on a host clock. The
    /// default (no per-call cancellation) is a plain `call`.
    fn call_with_deadline(
        &self,
        name: &str,
        args: &Value,
        _deadline: std::time::Duration,
        _deadline_error: &str,
    ) -> Result<Value, String> {
        self.call(name, args)
    }

    /// True once Rust's own hard handler timeout of the current request fired (it cancelled the
    /// request because of it). Hosts without such a timer report false.
    fn handler_timed_out(&self) -> bool {
        false
    }

    /// False when no host is attached (a plain `ish_invoke_json` call).
    fn attached(&self) -> bool {
        true
    }

    /// True once the call's cancellation token fired (a long-running operation stops at its next step).
    fn cancelled(&self) -> bool {
        false
    }
}

/// The host used when an operation is invoked through `ish_invoke_json`.
pub(crate) struct NoHost;

impl HostCall for NoHost {
    fn call(&self, name: &str, _args: &Value) -> Result<Value, String> {
        Err(format!(
            "host handler '{name}' is unavailable: this call has no host callback"
        ))
    }

    fn attached(&self) -> bool {
        false
    }
}

/// The operations `ish_ffi_call_with_handlers` accepts.
pub(crate) const HOST_OPERATIONS: &[&str] = &[
    "mcp.server.handle",
    "mcp.server.serve_stdio",
    "a2a.message.send",
    "data_policy.engine.check",
    "data_policy.engine.sanitize",
    "data_policy.engine.unmask",
];

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &dyn HostCall,
) -> Option<Result<Value, String>> {
    if let Some(refusal) = super::envelope::cancelled_before_start(op) {
        return Some(Err(refusal));
    }
    match op {
        "mcp.server.handle" => Some(
            super::mcp::server_call_request(op, args, reg)
                .and_then(|request| mcp_server_handle(request, host)),
        ),
        "mcp.server.serve_stdio" => Some(
            super::mcp::server_call_request(op, args, reg)
                .and_then(|request| mcp_server_serve_stdio(request, host, SharedInput::process())),
        ),
        "a2a.message.send" => Some(a2a_message_send(args, reg, host)),
        "data_policy.engine.check" => Some(data_policy_engine_check(args, reg, host)),
        "data_policy.engine.sanitize" => Some(data_policy_engine_sanitize(args, reg, host)),
        "data_policy.engine.unmask" => Some(data_policy_engine_unmask(args, reg, host)),
        _ => None,
    }
}

/// The host handler that answers data-policy requests (`data_policy.engine.*`).
pub(crate) const POLICY_ENGINE: &str = "policy_engine";

/// A host callback a Rust handle keeps (`ish_ffi_host_callback_open`): the handler its operations
/// call when a call registers none. Its close callback runs once, when the last reference is gone
/// (the owner was closed or the callback replaced, and no call still uses it).
pub(crate) struct RegisteredHostCallback {
    host: std::sync::Arc<dyn HostCall + Send>,
    close: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl RegisteredHostCallback {
    pub(crate) fn new(
        host: std::sync::Arc<dyn HostCall + Send>,
        close: Box<dyn FnOnce() + Send>,
    ) -> Self {
        Self {
            host,
            close: parking_lot::Mutex::new(Some(close)),
        }
    }
}

impl Drop for RegisteredHostCallback {
    fn drop(&mut self) {
        if let Some(close) = self.close.lock().take() {
            close();
        }
    }
}

/// `host.handlers.add`: the handler table (HostHandlers in every SDK) after registering `names`.
/// The table is the ordered list of handler names a host-handler call registers
/// (`registered_handlers`); the host keeps the handler behind each name. Every name must be a
/// non-empty string and unique: a name that appears twice (in `table`, in `names`, or in both) is
/// an `invalid_argument` error, never silently merged; a new name is appended.
pub(crate) fn host_handlers_add(args: &Value) -> Result<Value, String> {
    let names_of = |field: &str| -> Result<Vec<String>, String> {
        match args.get(field) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item.as_str() {
                    Some(name) if !name.is_empty() => Ok(name.to_owned()),
                    _ => Err(super::invalid_argument(format!(
                        "every {field} entry must be a non-empty host handler name"
                    ))),
                })
                .collect(),
            Some(_) => Err(super::invalid_argument(format!(
                "{field} must be an array of host handler names"
            ))),
        }
    };
    let mut table: Vec<String> = Vec::new();
    for name in names_of("table")?.into_iter().chain(names_of("names")?) {
        if table.contains(&name) {
            return Err(super::invalid_argument(format!(
                "host handler '{name}' is registered twice"
            )));
        }
        table.push(name);
    }
    Ok(json!({ "table": table }))
}

/// The handler names a handle can keep a host callback for, by handle kind: a data policy keeps
/// its `policy_engine`.
pub(crate) fn host_callback_owner(
    reg: &UniversalHandleRegistry,
    owner: &str,
    handler: &str,
) -> Result<(), String> {
    if reg.data_plane_policies.contains_key(owner) {
        return if handler == POLICY_ENGINE {
            Ok(())
        } else {
            Err(super::invalid_argument(format!(
                "a data policy keeps only the host handler '{POLICY_ENGINE}', not '{handler}'"
            )))
        };
    }
    Err(super::invalid_argument(format!(
        "'{owner}' is not an open handle that keeps host callbacks"
    )))
}

/// Keep `kept` as `owner`'s `handler`. An owner closed meanwhile keeps nothing: its close removes
/// the owner before the callbacks it keeps, so either that close finds this callback or the second
/// owner check here fails and the callback is dropped (which closes it).
pub(crate) fn keep_host_callback(
    reg: &UniversalHandleRegistry,
    owner: &str,
    handler: &str,
    kept: std::sync::Arc<RegisteredHostCallback>,
) {
    let key = (owner.to_owned(), handler.to_owned());
    reg.host_callbacks.insert(key.clone(), kept);
    if host_callback_owner(reg, owner, handler).is_err() {
        drop(reg.host_callbacks.remove(&key));
    }
}

/// The policy engine of one `data_policy.engine.*` call: the call's own host handler, or the one
/// the data policy keeps.
enum Engine<'a> {
    Call(&'a dyn HostCall),
    Kept(std::sync::Arc<RegisteredHostCallback>),
}

impl Engine<'_> {
    fn host(&self) -> &dyn HostCall {
        match self {
            Engine::Call(host) => *host,
            Engine::Kept(kept) => kept.host.as_ref(),
        }
    }
}

/// The host policy engine of a `data_policy.engine.*` call: the one the call registered, else the
/// one the data policy handle keeps (`DataPlanePolicy.with_engine`); without either Rust's own
/// policy (the data policy handle) decides.
fn policy_engine<'a>(
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &'a dyn HostCall,
) -> Result<Option<Engine<'a>>, String> {
    let registered = registered_handlers(args)?;
    if host.attached() && is_registered(&registered, POLICY_ENGINE) {
        return Ok(Some(Engine::Call(host)));
    }
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    Ok(reg
        .host_callbacks
        .get(&(handle.to_string(), POLICY_ENGINE.to_string()))
        .map(|kept| Engine::Kept(kept.clone())))
}

/// Ask the host policy engine; Rust validates and normalizes its answer (a bool or
/// {allowed, reason, sanitized_payload}), as it does for an agent run's policy callback.
fn policy_engine_decision(
    engine: &dyn HostCall,
    action: crate::permissions::PolicyCallbackAction,
    request: Value,
) -> Result<crate::permissions::PolicyCallbackDecision, String> {
    // A call made with a cancellation token (ish_ffi_call_with_completion_handlers) stops waiting when it fires.
    let result = match super::call_cancellation() {
        Some(cancel) => engine.call_cancelable(POLICY_ENGINE, &request, &cancel),
        None => engine.call(POLICY_ENGINE, &request),
    }?;
    crate::permissions::normalize_policy_callback_result(action, &result)
}

fn data_policy(
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<crate::permissions::NativeDataPlanePolicy, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    reg.data_plane_policies
        .get(handle)
        .map(|policy| policy.clone())
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid data policy handle"))
}

fn policy_party<'a>(args: &'a Value, field: &str, default: &'a str) -> Result<&'a str, String> {
    Ok(optional_str(args, field)?.unwrap_or(default))
}

/// The policy engine the data policy an agent run names (`data_policy_handle`) keeps
/// (`DataPlanePolicy.with_engine`), as the run's access control: a run given no policy callback
/// asks it every policy request, and the run's cancellation stops a pending answer.
pub(crate) fn kept_policy_engine(
    args: &Value,
    reg: &UniversalHandleRegistry,
    cancellation: Option<tokio_util::sync::CancellationToken>,
) -> Option<std::sync::Arc<dyn crate::permissions::DataPlaneAccessControl>> {
    let handle = args.get("data_policy_handle").and_then(Value::as_str)?;
    let kept = reg
        .host_callbacks
        .get(&(handle.to_string(), POLICY_ENGINE.to_string()))
        .map(|kept| kept.clone())?;
    Some(std::sync::Arc::new(super::DecisionAccessControl(
        KeptPolicyEngine { kept, cancellation },
    )))
}

/// A kept policy engine answering an agent run's policy requests.
struct KeptPolicyEngine {
    kept: std::sync::Arc<RegisteredHostCallback>,
    cancellation: Option<tokio_util::sync::CancellationToken>,
}

impl super::PolicyDecisions for KeptPolicyEngine {
    fn decision(
        &self,
        action: crate::permissions::PolicyCallbackAction,
        request: Value,
    ) -> Result<crate::permissions::PolicyCallbackDecision, String> {
        let result = match &self.cancellation {
            Some(cancel) => self
                .kept
                .host
                .call_cancelable(POLICY_ENGINE, &request, cancel),
            None => self.kept.host.call(POLICY_ENGINE, &request),
        }
        .inspect_err(|error| {
            // The engine answers as the run's policy callback: its failure is named as one.
            if let Some(id) = ish_data_plane::callback_failure::first_id(error) {
                super::host_failure::note(id, "policy", None);
            }
        })?;
        crate::permissions::normalize_policy_callback_result(action, &result)
    }
}

/// `data_policy.engine.check`: may `agent_name` move data from `source_tool` to `target_tool`?
/// The host policy engine decides when registered; otherwise the data policy handle does.
fn data_policy_engine_check(
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &dyn HostCall,
) -> Result<Value, String> {
    let policy = data_policy(args, reg)?;
    let agent = policy_party(args, "agent_name", "agent")?;
    let source = policy_party(args, "source_tool", "")?;
    let target = policy_party(args, "target_tool", "")?;
    let payload = optional_str(args, "payload")?.unwrap_or("");
    match policy_engine(args, reg, host)? {
        Some(engine) => {
            let decision = policy_engine_decision(
                engine.host(),
                crate::permissions::PolicyCallbackAction::Authorize,
                json!({
                    "action": "authorize",
                    "calling_agent": agent,
                    "source_tool": source,
                    "target_tool": target,
                    "payload_length": payload.len(),
                }),
            )?;
            Ok(json!({"allowed": decision.allowed, "reason": decision.reason}))
        }
        None => Ok(json!({
            "allowed": policy.check_access_with_target(agent, target, source),
            "reason": null,
        })),
    }
}

/// Sanitize one payload: the host policy engine may refuse it (permission_denied) or return its
/// own sanitized text; otherwise Rust's sanitizer of the data policy handle applies.
fn engine_sanitize(
    engine: Option<&dyn HostCall>,
    policy: &crate::permissions::NativeDataPlanePolicy,
    agent: &str,
    source: &str,
    target: &str,
    payload: &str,
) -> Result<String, String> {
    if let Some(engine) = engine {
        let decision = policy_engine_decision(
            engine,
            crate::permissions::PolicyCallbackAction::Sanitize,
            json!({
                "action": "sanitize",
                "calling_agent": agent,
                "source_tool": source,
                "target_tool": target,
                "payload": payload,
            }),
        )?;
        if !decision.allowed {
            return Err(super::coded_error(
                "permission_denied",
                decision
                    .reason
                    .unwrap_or_else(|| "Custom policy denied sanitization".to_string()),
            ));
        }
        if let Some(sanitized) = decision.sanitized_payload {
            return Ok(sanitized);
        }
    }
    Ok(policy.sanitize(payload))
}

/// `data_policy.engine.sanitize`: the payload as the host policy engine (when registered) and the
/// data policy handle sanitize it.
fn data_policy_engine_sanitize(
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &dyn HostCall,
) -> Result<Value, String> {
    let policy = data_policy(args, reg)?;
    let payload = optional_str(args, "payload")?.unwrap_or("");
    let engine = policy_engine(args, reg, host)?;
    let sanitized = engine_sanitize(
        engine.as_ref().map(Engine::host),
        &policy,
        policy_party(args, "agent_name", "agent")?,
        policy_party(args, "source_tool", "unknown")?,
        policy_party(args, "target_tool", "*")?,
        payload,
    )?;
    Ok(json!({"sanitized": sanitized}))
}

/// `data_policy.engine.unmask`: unmask secret references in `value` with the secret masker
/// `masker_handle`; every string the policy must process is sanitized as
/// `data_policy.engine.sanitize` does (the host policy engine first, when registered).
fn data_policy_engine_unmask(
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &dyn HostCall,
) -> Result<Value, String> {
    let policy = data_policy(args, reg)?;
    let engine = policy_engine(args, reg, host)?;
    let engine = engine.as_ref().map(Engine::host);
    let masker = args
        .get("masker_handle")
        .and_then(Value::as_str)
        .ok_or_else(|| super::invalid_argument("masker_handle is required"))?;
    let mut request = args.clone();
    request["handle"] = json!(masker);
    if engine.is_none() {
        request["policy_handle"] = args["handle"].clone();
    }
    let mut value = super::permissions::unmask_nested_value(&request, reg, engine.is_some())?;
    if engine.is_some() {
        let agent = policy_party(args, "principal", "agent")?;
        let target = policy_party(args, "target_tool", "*")?;
        let mut paths = Vec::new();
        super::permissions::host_sanitize_paths(
            args.get("value").unwrap_or(&Value::Null),
            &value,
            &super::permissions::parse_opaque_paths(args)?,
            false,
            &mut Vec::new(),
            &mut paths,
        );
        for path in paths {
            let mut slot = &mut value;
            for segment in path.as_array().into_iter().flatten() {
                slot = match segment {
                    Value::String(key) => &mut slot[key.as_str()],
                    Value::Number(index) => &mut slot[index.as_u64().unwrap_or(0) as usize],
                    _ => break,
                };
            }
            if let Value::String(text) = slot {
                *text = engine_sanitize(engine, &policy, agent, "unknown", target, text)?;
            }
        }
    }
    Ok(json!({"value": value}))
}

fn registered_handlers(args: &Value) -> Result<Option<HashSet<String>>, String> {
    match args.get("registered_handlers") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| {
                name.as_str().map(str::to_owned).ok_or_else(|| {
                    crate::ffi::invalid_type("registered_handlers must be an array of strings")
                })
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(crate::ffi::invalid_type(
            "registered_handlers must be an array of strings",
        )),
    }
}

fn is_registered(registered: &Option<HashSet<String>>, name: &str) -> bool {
    registered.as_ref().is_none_or(|names| names.contains(name))
}

/// The descriptor lists of an MCP server request and the member that identifies each entry.
const MCP_DESCRIPTOR_LISTS: [(&str, &str); 4] = [
    ("tools", "name"),
    ("resources", "uri"),
    ("resource_templates", "uriTemplate"),
    ("prompts", "name"),
];

/// Descriptor lists: the first registration of a key wins, so the listing and the handler table
/// the host builds from the same lists agree. The list is moved out of `args`.
fn first_registration(args: &mut Value, field: &str, key: &str) -> Result<Vec<Value>, String> {
    let items = match args.get_mut(field).map(Value::take) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(super::invalid_argument(format!(
                "{field} must be an array of objects"
            )))
        }
    };
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for item in items {
        let object = item.as_object().ok_or_else(|| {
            super::invalid_argument(format!("{field} must be an array of objects"))
        })?;
        let identity = object.get(key).and_then(Value::as_str).ok_or_else(|| {
            super::invalid_argument(format!("every {field} entry requires a string {key}"))
        })?;
        if seen.insert(identity.to_owned()) {
            kept.push(item);
        }
    }
    Ok(kept)
}

fn optional_str<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(crate::ffi::invalid_type(format!(
            "{field} must be a string"
        ))),
    }
}

/// Resource bytes are carried as base64 (`{"base64", "mime_type"?}`) instead of a JSON array of
/// integers. Rust builds the blob content itself; `Err` is a read failure.
fn base64_resource(action: &Value, result: &Value) -> Option<Result<Value, String>> {
    let encoded = result.get("base64")?.as_str()?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded);
    if decoded.is_err() {
        return Some(Err(crate::ffi::invalid_argument(
            "resource base64 is invalid",
        )));
    }
    let uri = action.get("uri").and_then(Value::as_str).unwrap_or("");
    let mime = result
        .get("mime_type")
        .or_else(|| result.get("mimeType"))
        .and_then(Value::as_str)
        .or_else(|| action.get("mime_type").and_then(Value::as_str))
        .unwrap_or("application/octet-stream");
    Some(Ok(
        json!({"contents": [{"uri": uri, "mimeType": mime, "blob": encoded}]}),
    ))
}

/// What an MCP host handler receives (the 0.1.2 handler inputs): a tool, template or prompt handler
/// gets its arguments object (`{}` when the request had none), a resource reader `{"uri"}`, and the
/// completion handler `{"reference", "argument", "context"}`. Rust keeps the full action for
/// completing the result.
fn mcp_handler_input(action: &Value) -> Value {
    let field = |name: &str| action.get(name).cloned().unwrap_or(Value::Null);
    let callback_id = action
        .get("callback_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    match action.get("action").and_then(Value::as_str) {
        Some("read_resource") if callback_id.starts_with("resource:") => {
            json!({"uri": field("uri")})
        }
        Some("complete") => json!({
            "reference": field("reference"),
            "argument": field("argument"),
            "context": field("context"),
        }),
        _ => match action.get("arguments") {
            Some(arguments @ Value::Object(_)) => arguments.clone(),
            _ => json!({}),
        },
    }
}

/// The registered handler names and descriptor lists of an MCP server request, parsed once per call.
struct McpCatalog {
    registered: Option<HashSet<String>>,
    tools: Vec<Value>,
    resources: Vec<Value>,
    templates: Vec<Value>,
    prompts: Vec<Value>,
}

impl McpCatalog {
    /// Takes the descriptor lists out of `args`.
    fn take(args: &mut Value) -> Result<Self, String> {
        let registered = registered_handlers(args)?;
        let [tools, resources, templates, prompts] =
            MCP_DESCRIPTOR_LISTS.map(|(field, key)| first_registration(args, field, key));
        Ok(Self {
            registered,
            tools: tools?,
            resources: resources?,
            templates: templates?,
            prompts: prompts?,
        })
    }
}

/// The other members of an MCP server request that shape its answers.
struct McpOptions<'a> {
    instructions: Option<&'a str>,
    server_name: Option<&'a str>,
    server_version: Option<&'a str>,
    page_size: usize,
}

impl<'a> McpOptions<'a> {
    fn parse(args: &'a Value) -> Result<Self, String> {
        Ok(Self {
            instructions: optional_str(args, "instructions")?,
            server_name: optional_str(args, "server_name")?,
            server_version: optional_str(args, "server_version")?,
            // Unset keeps Rust's default catalog page size (100 items).
            page_size: super::overrides::positive_usize(args, "catalog_page_size")?
                .unwrap_or(crate::mcp::MCP_CATALOG_PAGE_SIZE),
        })
    }

    fn name(&self) -> &'a str {
        self.server_name.unwrap_or("ish-mcp-server")
    }

    fn version(&self) -> &'a str {
        self.server_version.unwrap_or(env!("CARGO_PKG_VERSION"))
    }
}

/// Rust's dispatch of one request given as text (a stdio line, or a string `request`).
fn mcp_dispatch_text(raw: &str, catalog: &McpCatalog, options: &McpOptions) -> Value {
    crate::mcp::server_dispatch_json_paged(
        raw,
        options.name(),
        options.version(),
        &catalog.tools,
        &catalog.resources,
        &catalog.templates,
        &catalog.prompts,
        options.instructions,
        options.page_size,
    )
}

fn mcp_server_handle(mut args: Value, host: &dyn HostCall) -> Result<Value, String> {
    let request = args
        .get_mut("request")
        .map(Value::take)
        .ok_or("mcp.server.handle requires request")?;
    let catalog = McpCatalog::take(&mut args)?;
    let options = McpOptions::parse(&args)?;
    let action = match request.as_str() {
        Some(raw) => mcp_dispatch_text(raw, &catalog, &options),
        None => crate::mcp::server_dispatch_paged(
            &request,
            options.name(),
            options.version(),
            &catalog.tools,
            &catalog.resources,
            &catalog.templates,
            &catalog.prompts,
            options.instructions,
            options.page_size,
        ),
    };
    let response = mcp_server_answer(action, &catalog, &options, host)?;
    Ok(json!({"response": response}))
}

/// The response to a dispatched request, calling the host handler when the action needs one; null
/// when there is nothing to answer.
fn mcp_server_answer(
    mut action: Value,
    catalog: &McpCatalog,
    options: &McpOptions,
    host: &dyn HostCall,
) -> Result<Value, String> {
    match action.get("action").and_then(Value::as_str) {
        Some("ignore") => return Ok(Value::Null),
        Some("respond") => {
            return Ok(action
                .get_mut("response")
                .map(Value::take)
                .unwrap_or(Value::Null))
        }
        _ => {}
    }
    let callback_id = action
        .get("callback_id")
        .and_then(Value::as_str)
        .ok_or("MCP dispatch returned an action without a callback_id")?
        .to_owned();
    if !host.attached() {
        return Err(format!(
            "mcp.server.handle needs host handler '{callback_id}'; call it through ish_ffi_call_with_handlers"
        ));
    }
    let outcome = if is_registered(&catalog.registered, &callback_id) {
        host.call(&callback_id, &mcp_handler_input(&action))
    } else {
        Err("host callback is not registered".to_string())
    };
    let (result, callback_error, message) = match outcome {
        Ok(result) => match base64_resource(&action, &result) {
            Some(Ok(contents)) => (contents, false, String::new()),
            Some(Err(message)) => (Value::Null, true, message),
            None => (result, false, String::new()),
        },
        // The handler failure is answered to the MCP client: it names no callback.
        Err(message) => (
            Value::Null,
            true,
            ish_data_plane::callback_failure::strip_owned(message),
        ),
    };
    crate::mcp::complete_server_callback(
        &action,
        result,
        callback_error,
        &message,
        options.server_name.unwrap_or(""),
        options.server_version.unwrap_or(""),
    )
}

/// Reserved handler that reads the next chunk of the stdio input: it receives `{"max_bytes"}` and
/// returns that chunk base64-encoded (`""` at end of input). Absent from `registered_handlers`:
/// Rust reads the process's standard input.
pub(crate) const STDIO_READ: &str = "__ish_stdio_read";
/// Reserved handler that writes one response line: it receives `{"data"}` (the line, `\n`
/// included) and returns anything. Absent: Rust writes the process's standard output.
pub(crate) const STDIO_WRITE: &str = "__ish_stdio_write";
/// Longest stdio message line, in bytes, when `max_line_bytes` is omitted.
pub(crate) const MCP_STDIO_MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const STDIO_CHUNK_BYTES: u64 = 64 * 1024;

/// The input of the stdio loop: the host's read handler, or the process's standard input.
enum StdioInput {
    Host,
    Process(Arc<SharedInput>),
}

impl StdioInput {
    /// The next chunk; empty at end of input.
    fn next(&self, host: &dyn HostCall) -> Result<Vec<u8>, String> {
        match self {
            Self::Host => {
                let chunk = host
                    .call(STDIO_READ, &json!({"max_bytes": STDIO_CHUNK_BYTES}))
                    .map_err(|error| cancelled_or(host, error))?;
                match chunk {
                    Value::Null => Ok(Vec::new()),
                    Value::String(text) => base64::engine::general_purpose::STANDARD
                        .decode(text)
                        .map_err(|_| format!("{STDIO_READ} must return base64 text")),
                    _ => Err(format!("{STDIO_READ} must return base64 text")),
                }
            }
            Self::Process(input) => input.next(host),
        }
    }
}

/// An input that successive stdio serve calls share. A thread reads one chunk only while a call waits
/// for one, so a cancelled call stops waiting at once, and what that thread then reads goes to the next
/// call.
struct SharedInput {
    source: parking_lot::Mutex<Box<dyn std::io::Read + Send>>,
    read: parking_lot::Mutex<PendingRead>,
    arrived: parking_lot::Condvar,
}

enum PendingRead {
    Idle,
    Reading,
    /// A chunk (empty at end of input) or a read error that no call has taken yet.
    Done(Result<Vec<u8>, String>),
}

impl SharedInput {
    fn new(source: impl std::io::Read + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            source: parking_lot::Mutex::new(Box::new(source)),
            read: parking_lot::Mutex::new(PendingRead::Idle),
            arrived: parking_lot::Condvar::new(),
        })
    }

    /// The process's standard input.
    fn process() -> Arc<Self> {
        static INPUT: std::sync::OnceLock<Arc<SharedInput>> = std::sync::OnceLock::new();
        Arc::clone(INPUT.get_or_init(|| Self::new(std::io::stdin())))
    }

    fn next(self: &Arc<Self>, host: &dyn HostCall) -> Result<Vec<u8>, String> {
        let mut read = self.read.lock();
        loop {
            if host.cancelled() {
                return Err(CANCELLED.into());
            }
            match std::mem::replace(&mut *read, PendingRead::Reading) {
                PendingRead::Done(chunk) => {
                    *read = PendingRead::Idle;
                    return chunk;
                }
                PendingRead::Idle => {
                    let input = Arc::clone(self);
                    if let Err(error) =
                        super::spawn_thread("ish-stdio-input", move || input.read_chunk())
                    {
                        *read = PendingRead::Idle;
                        return Err(error);
                    }
                }
                PendingRead::Reading => {}
            }
            self.arrived
                .wait_for(&mut read, std::time::Duration::from_millis(50));
        }
    }

    fn read_chunk(&self) {
        let mut buffer = vec![0u8; STDIO_CHUNK_BYTES as usize];
        let mut source = self.source.lock();
        let chunk = loop {
            match source.read(&mut buffer) {
                Ok(n) => break Ok(buffer[..n].to_vec()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => break Err(format!("reading standard input failed: {error}")),
            }
        };
        drop(source);
        *self.read.lock() = PendingRead::Done(chunk);
        self.arrived.notify_all();
    }
}

const CANCELLED: &str = "operation cancelled";

/// A stdio handler that fails because the call was cancelled (a read waiting on the host's cancellation primitive)
/// ends the loop as cancelled, the same as a cancellation seen between lines.
fn cancelled_or(host: &dyn HostCall, error: String) -> String {
    if host.cancelled() {
        CANCELLED.into()
    } else {
        error
    }
}

fn stdio_write(host: &dyn HostCall, host_writes: bool, response: &Value) -> Result<(), String> {
    let line = format!("{response}\n");
    if host_writes {
        return host
            .call(STDIO_WRITE, &json!({"data": line}))
            .map(|_| ())
            .map_err(|error| cancelled_or(host, error));
    }
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("writing standard output failed: {error}"))
}

/// The response to one stdio line: Rust's MCP answer, a parse error for a line that is not UTF-8,
/// and for a request whose handling failed the JSON-RPC error for its id (a line with no id has no
/// one to answer). Only a cancellation ends the loop.
/// The parse error mcp.server.handle answers a malformed line with (no id: none could be read).
fn stdio_parse_error(message: &str) -> Value {
    json!({"jsonrpc": "2.0", "error": {"code": -32700, "message": message}})
}

fn stdio_line_response(
    catalog: &McpCatalog,
    options: &Result<McpOptions, String>,
    line: &[u8],
    host: &dyn HostCall,
) -> Result<Option<Value>, String> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Ok(Some(stdio_parse_error("Parse error")));
    };
    let answer = options.as_ref().map_err(String::clone).and_then(|options| {
        let action = mcp_dispatch_text(text, catalog, options);
        mcp_server_answer(action, catalog, options, host)
    });
    match answer {
        Ok(response) => Ok(Some(response).filter(|r| !r.is_null())),
        Err(_) if host.cancelled() => Err(CANCELLED.into()),
        Err(error) => {
            let id = serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|value| value.get("id").cloned())
                .filter(|id| !id.is_null());
            Ok(id.map(|id| crate::mcp::server_error(id, -32603, &error)))
        }
    }
}

/// The MCP stdio server loop: one JSON-RPC message per line (`\n`, a trailing `\r` removed), blank
/// lines skipped, a line longer than `max_line_bytes` answered with a parse error and skipped, each
/// response written as one line. Ends at end of input with the number of messages handled; a failed
/// read fails the call.
fn mcp_server_serve_stdio(
    mut args: Value,
    host: &dyn HostCall,
    stdin: Arc<SharedInput>,
) -> Result<Value, String> {
    if !host.attached() {
        return Err(crate::ffi::invalid_argument(
            "mcp.server.serve_stdio needs a host; call it through ish_ffi_call_with_handlers",
        ));
    }
    // A malformed descriptor list fails the serve call itself, not every message.
    let catalog = McpCatalog::take(&mut args)?;
    let max_line = match args.get("max_line_bytes") {
        None | Some(Value::Null) => MCP_STDIO_MAX_LINE_BYTES,
        Some(value) => value.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            crate::ffi::invalid_argument("max_line_bytes must be a positive integer")
        })?,
    } as usize;
    // A malformed option is each message's error.
    let options = McpOptions::parse(&args);
    let lists = |name: &str| {
        catalog
            .registered
            .as_ref()
            .is_some_and(|names| names.contains(name))
    };
    let (host_reads, host_writes) = (lists(STDIO_READ), lists(STDIO_WRITE));
    let input = if host_reads {
        StdioInput::Host
    } else {
        StdioInput::Process(stdin)
    };
    let mut pending: Vec<u8> = Vec::new();
    let mut overlong = false;
    let mut handled: u64 = 0;
    let serve = |line: &[u8], overlong: bool, handled: &mut u64| -> Result<(), String> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let response = if overlong {
            Some(stdio_parse_error(&format!(
                "Parse error: message exceeds max_line_bytes ({max_line})"
            )))
        } else if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        } else {
            *handled += 1;
            stdio_line_response(&catalog, &options, line, host)?
        };
        match response {
            Some(response) => stdio_write(host, host_writes, &response),
            None => Ok(()),
        }
    };
    loop {
        if host.cancelled() {
            return Err(CANCELLED.into());
        }
        let chunk = input.next(host)?;
        if chunk.is_empty() {
            if overlong || !pending.is_empty() {
                serve(&pending, overlong, &mut handled)?;
            }
            return Ok(json!({"messages": handled}));
        }
        for byte in chunk {
            if byte == b'\n' {
                let line = std::mem::take(&mut pending);
                serve(&line, overlong, &mut handled)?;
                overlong = false;
            } else if overlong {
                continue;
            } else if pending.len() >= max_line {
                pending.clear();
                overlong = true;
            } else {
                pending.push(byte);
            }
        }
    }
}

fn a2a_message_send(
    args: &Value,
    reg: &UniversalHandleRegistry,
    host: &dyn HostCall,
) -> Result<Value, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    let message = ish_data_plane::protocols::build_a2a_message(
        args.get("message")
            .filter(|message| message.is_object())
            .ok_or_else(|| {
                crate::ffi::invalid_argument("a2a.message.send requires a message object")
            })?,
    )
    .map_err(super::invalid_argument)?;
    let registered = registered_handlers(args)?;
    // One function serves one name: a second one under it is refused, as by a fleet or an HTTP server, before the
    // message is recorded.
    let mut listed = HashSet::new();
    if let Some(name) = args["registered_handlers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|name| !listed.insert(*name))
    {
        return Err(super::host_dispatch::duplicate_name(name));
    }
    // Do not hold the registry entry while the host handler runs: it may use the same router.
    let route = {
        let log = reg
            .a2a_logs
            .get(handle)
            .ok_or_else(|| crate::ffi::invalid_argument("Invalid A2A log handle"))?;
        log.prepare_route(message.clone())
    };
    if route.get("status").and_then(Value::as_str) != Some("dispatched") {
        return Ok(route);
    }
    let recipient = message
        .get("recipient")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !host.attached() {
        return Err(crate::ffi::invalid_argument(format!(
            "a2a.message.send needs the host handler for '{recipient}'; call it through ish_ffi_call_with_handlers"
        )));
    }
    if !is_registered(&registered, recipient) {
        return Err(format!(
            "no callback registered for A2A endpoint '{recipient}'"
        ));
    }
    let result = host.call(recipient, &message)?;
    Ok(json!({"status": "dispatched", "result": result}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::{global_registry, ish_invoke_json};
    use parking_lot::Mutex;

    type Answer = Box<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    /// Records every handler call; answers from a table of closures.
    struct Mock {
        calls: Mutex<Vec<(String, Value)>>,
        answer: Answer,
    }

    impl Mock {
        fn new(
            answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                answer: Box::new(answer),
            }
        }

        fn names(&self) -> Vec<String> {
            self.calls
                .lock()
                .iter()
                .map(|(name, _)| name.clone())
                .collect()
        }
    }

    impl HostCall for Mock {
        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.calls.lock().push((name.to_owned(), args.clone()));
            (self.answer)(name, args)
        }
    }

    fn run(op: &str, args: Value, host: &dyn HostCall) -> Result<Value, String> {
        dispatch(op, &args, global_registry(), host).expect("host operation")
    }

    fn create(op: &str) -> String {
        let response: Value = serde_json::from_str(&ish_invoke_json(op, "{}")).unwrap();
        response["data"]["handle"].as_str().unwrap().to_owned()
    }

    /// A new MCP server holding the test catalog (a repeated tool name: the first one wins).
    fn mcp_server() -> String {
        let call = |op: &str, request: Value| -> Value {
            let out: Value =
                serde_json::from_str(&ish_invoke_json(op, &request.to_string())).unwrap();
            assert_eq!(out["ok"], true, "{op}: {out}");
            out["data"].clone()
        };
        let handle = call(
            "mcp.server.create",
            json!({"server_name": "t", "server_version": "1", "instructions": "be kind"}),
        )["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        for (kind, descriptor) in [
            (
                "tool",
                json!({"name": "echo", "description": "first", "inputSchema": {"type": "object"}}),
            ),
            (
                "tool",
                json!({"name": "echo", "description": "second duplicate"}),
            ),
            (
                "resource",
                json!({"uri": "file:///a", "name": "a", "mimeType": "text/plain"}),
            ),
            (
                "template",
                json!({"uriTemplate": "file:///t/{id}", "name": "t"}),
            ),
            (
                "prompt",
                json!({"name": "greet", "description": "hello", "arguments": [{"name": "who"}]}),
            ),
        ] {
            call(
                "mcp.server.register",
                json!({"handle": handle, "kind": kind, "descriptor": descriptor, "has_handler": true}),
            );
        }
        handle
    }

    fn mcp_payload(request: Value) -> Value {
        json!({"request": request, "handle": mcp_server()})
    }

    fn rpc(id: i64, method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    #[test]
    fn host_handlers_add_keeps_one_ordered_entry_per_name() {
        let added = |payload: &str| -> Value {
            serde_json::from_str(&ish_invoke_json("host.handlers.add", payload)).unwrap()
        };
        let out = added(r#"{"table":["b","a"],"names":["c"]}"#);
        assert_eq!(out["data"]["table"], json!(["b", "a", "c"]), "{out}");
        assert_eq!(added(r#"{"names":["x"]}"#)["data"]["table"], json!(["x"]));
        for (twice, name) in [
            (r#"{"names":["b","a","b"]}"#, "b"),
            (r#"{"table":["b","a"],"names":["c","a"]}"#, "a"),
            (r#"{"table":["b","b"],"names":[]}"#, "b"),
        ] {
            let out = added(twice);
            assert_eq!(out["code"], "invalid_argument", "{twice}: {out}");
            assert_eq!(
                out["error"],
                format!("host handler '{name}' is registered twice"),
                "{twice}"
            );
        }
        for bad in [r#"{"names":[""]}"#, r#"{"names":[1]}"#, r#"{"table":"a"}"#] {
            let out = added(bad);
            assert_eq!(out["ok"], false, "{bad}: {out}");
            assert_eq!(out["code"], "invalid_argument", "{bad}: {out}");
        }
    }

    #[test]
    fn a_kept_policy_engine_answers_runs_and_engine_calls_until_its_policy_closes() {
        let reg = global_registry();
        let policy = create("data_policy.create");
        let run = json!({"data_policy_handle": policy});
        assert!(
            kept_policy_engine(&run, reg, None).is_none(),
            "a policy without an engine leaves the run's policy to Rust"
        );
        assert!(host_callback_owner(reg, &policy, "tool").is_err());
        assert!(host_callback_owner(reg, "nope", POLICY_ENGINE).is_err());
        host_callback_owner(reg, &policy, POLICY_ENGINE).unwrap();
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = closed.clone();
        let engine: std::sync::Arc<dyn HostCall + Send> =
            std::sync::Arc::new(Mock::new(|name, request| {
                assert_eq!(name, POLICY_ENGINE);
                Ok(json!({"allowed": request["action"] != "deny", "reason": "kept"}))
            }));
        reg.host_callbacks.insert(
            (policy.clone(), POLICY_ENGINE.to_owned()),
            std::sync::Arc::new(RegisteredHostCallback::new(
                engine,
                Box::new(move || seen.store(true, std::sync::atomic::Ordering::SeqCst)),
            )),
        );
        // An agent run naming the policy asks the kept engine.
        let access = kept_policy_engine(&run, reg, None).expect("the kept engine");
        assert!(access.check_access("agent", "a", "b", 3).unwrap());
        assert_eq!(
            access.sanitize_payload("agent", "a", "b", "x").unwrap(),
            None
        );
        // A run holds the engine until it ends (the engine is released once no run uses it).
        drop(access);
        // data_policy.engine.check without a handler of its own asks the kept engine.
        let checked = dispatch(
            "data_policy.engine.check",
            &json!({"handle": policy, "source_tool": "a", "target_tool": "b"}),
            reg,
            &NoHost,
        )
        .expect("host operation")
        .unwrap();
        assert_eq!(checked["reason"], "kept");
        let _ = ish_invoke_json("handle.close", &json!({"handle": policy}).to_string());
        assert!(
            closed.load(std::sync::atomic::Ordering::SeqCst),
            "closing the policy releases its engine"
        );
        assert!(!reg
            .host_callbacks
            .contains_key(&(policy.clone(), POLICY_ENGINE.to_owned())));
    }

    fn kept_engine(
        closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::sync::Arc<RegisteredHostCallback> {
        let engine: std::sync::Arc<dyn HostCall + Send> =
            std::sync::Arc::new(Mock::new(|_, _| Ok(json!({"allowed": true}))));
        std::sync::Arc::new(RegisteredHostCallback::new(
            engine,
            Box::new(move || closed.store(true, std::sync::atomic::Ordering::SeqCst)),
        ))
    }

    /// A host callback registered while its policy is closing (between the close's two steps) is
    /// not left behind for the closed policy: it is closed.
    #[test]
    fn a_host_callback_registered_while_its_policy_closes_is_closed() {
        let reg = global_registry();
        let policy = create("data_policy.create");
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let registered = closed.clone();
        let owner = policy.clone();
        crate::ffi::test_pause::set("data_policy.close.policy_removed", &policy, move || {
            // What `ish_ffi_host_callback_open` does after its first owner check passed.
            keep_host_callback(
                global_registry(),
                &owner,
                POLICY_ENGINE,
                kept_engine(registered.clone()),
            );
        });
        let out = ish_invoke_json("handle.close", &json!({"handle": policy}).to_string());
        crate::ffi::test_pause::clear(&policy);
        assert!(out.contains("\"ok\":true"), "{out}");
        assert!(!reg
            .host_callbacks
            .contains_key(&(policy.clone(), POLICY_ENGINE.to_owned())));
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// Closing a policy closes its kept callbacks outside the callback map's lock: a close notice
    /// that reads the map returns.
    #[test]
    fn a_kept_callback_closes_outside_the_callback_map_lock() {
        let policy = create("data_policy.create");
        let key = (policy.clone(), POLICY_ENGINE.to_owned());
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let looked_up = key.clone();
        let engine: std::sync::Arc<dyn HostCall + Send> =
            std::sync::Arc::new(Mock::new(|_, _| Ok(json!({"allowed": true}))));
        keep_host_callback(
            global_registry(),
            &policy,
            POLICY_ENGINE,
            std::sync::Arc::new(RegisteredHostCallback::new(
                engine,
                Box::new(move || {
                    let present = global_registry().host_callbacks.contains_key(&looked_up);
                    let _ = seen_tx.send(present);
                }),
            )),
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let closer = std::thread::spawn(move || {
            let out = ish_invoke_json("handle.close", &json!({"handle": policy}).to_string());
            let _ = done_tx.send(out);
        });
        let present = seen_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the kept callback was never closed");
        let out = done_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("closing the policy did not return");
        closer.join().unwrap();
        assert!(out.contains("\"ok\":true"), "{out}");
        assert!(!present, "the callback is out of the map when it closes");
    }

    #[test]
    fn mcp_lists_and_initializes_without_calling_the_host() {
        let host = Mock::new(|_, _| Err("must not be called".into()));
        let init = run(
            "mcp.server.handle",
            mcp_payload(rpc(1, "initialize", json!({}))),
            &host,
        )
        .unwrap();
        assert_eq!(init["response"]["result"]["instructions"], "be kind");
        assert_eq!(init["response"]["result"]["serverInfo"]["name"], "t");
        let listed = run(
            "mcp.server.handle",
            mcp_payload(rpc(2, "tools/list", json!({}))),
            &host,
        )
        .unwrap();
        // First registration wins: one `echo`, described by the first entry.
        let tools = listed["response"]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["description"], "first");
        let note = run(
            "mcp.server.handle",
            mcp_payload(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})),
            &host,
        )
        .unwrap();
        assert_eq!(note["response"], Value::Null);
        let parse = run("mcp.server.handle", mcp_payload(json!("{not json")), &host).unwrap();
        assert_eq!(parse["response"]["error"]["code"], -32700);
        assert!(host.names().is_empty());
    }

    #[test]
    fn mcp_calls_tool_handler_with_the_action_and_completes_the_result() {
        let host = Mock::new(|name, action| {
            assert_eq!(name, "tool:echo");
            Ok(json!({"echo": action["arguments"]}))
        });
        let request = rpc(
            3,
            "tools/call",
            json!({"name": "echo", "arguments": {"x": 1}}),
        );
        let out = run("mcp.server.handle", mcp_payload(request), &host).unwrap();
        assert_eq!(host.names(), ["tool:echo"]);
        let text = out["response"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("\"echo\""), "{out}");
        assert_eq!(out["response"]["id"], 3);
    }

    #[test]
    fn mcp_tool_failure_and_unregistered_handler_become_tool_errors() {
        let failing = Mock::new(|_, _| Err("boom".into()));
        let request = rpc(4, "tools/call", json!({"name": "echo", "arguments": {}}));
        let out = run("mcp.server.handle", mcp_payload(request.clone()), &failing).unwrap();
        assert_eq!(out["response"]["result"]["isError"], true);
        assert!(out["response"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Error executing tool: boom"));

        let idle = Mock::new(|_, _| Ok(json!("unused")));
        let mut payload = mcp_payload(request);
        payload["registered_handlers"] = json!(["prompt:greet"]);
        let out = run("mcp.server.handle", payload, &idle).unwrap();
        assert!(
            idle.names().is_empty(),
            "Rust must not call an unlisted handler"
        );
        assert_eq!(out["response"]["result"]["isError"], true);
        assert!(out["response"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("host callback is not registered"));
    }

    #[test]
    fn mcp_resources_templates_prompts_and_completion() {
        let host = Mock::new(|name, action| match name {
            "resource:file:///a" => Ok(json!("hello")),
            "template:file:///t/{id}" => Ok(json!({
                "base64": base64::engine::general_purpose::STANDARD.encode([1u8, 2, 255]),
                "mime_type": "application/x-test",
            })),
            "prompt:greet" => Ok(json!([
                {"role": "user", "content": {"type": "text", "text": action["who"]}}
            ])),
            "completion" => Ok(json!({"completion": {"values": ["a", "b"]}})),
            other => Err(format!("unexpected {other}")),
        });
        let text = run(
            "mcp.server.handle",
            mcp_payload(rpc(5, "resources/read", json!({"uri": "file:///a"}))),
            &host,
        )
        .unwrap();
        assert_eq!(text["response"]["result"]["contents"][0]["text"], "hello");

        let blob = run(
            "mcp.server.handle",
            mcp_payload(rpc(6, "resources/read", json!({"uri": "file:///t/9"}))),
            &host,
        )
        .unwrap();
        let content = &blob["response"]["result"]["contents"][0];
        assert_eq!(content["mimeType"], "application/x-test");
        assert_eq!(content["blob"], "AQL/");
        assert_eq!(content["uri"], "file:///t/9");

        let prompt = run(
            "mcp.server.handle",
            mcp_payload(rpc(
                7,
                "prompts/get",
                json!({"name": "greet", "arguments": {"who": "ada"}}),
            )),
            &host,
        )
        .unwrap();
        assert_eq!(
            prompt["response"]["result"]["messages"][0]["content"]["text"],
            "ada"
        );

        let completion = run(
            "mcp.server.handle",
            mcp_payload(rpc(
                8,
                "completion/complete",
                json!({"ref": {"type": "ref/prompt", "name": "greet"}, "argument": {"name": "undeclared", "value": "a"}}),
            )),
            &host,
        );
        // `greet` declares no `undeclared` argument, so Rust rejects it before any host call.
        assert_eq!(completion.unwrap()["response"]["error"]["code"], -32602);
        assert!(!host.names().contains(&"completion".to_string()));
        // The handlers receive the 0.1.2 inputs, not Rust's callback action.
        let inputs: Vec<(String, Value)> = host.calls.lock().clone();
        assert_eq!(
            inputs,
            vec![
                (
                    "resource:file:///a".to_string(),
                    json!({"uri": "file:///a"})
                ),
                ("template:file:///t/{id}".to_string(), json!({"id": "9"})),
                ("prompt:greet".to_string(), json!({"who": "ada"})),
            ]
        );
    }

    #[test]
    fn mcp_completion_reaches_the_host_and_resource_failures_are_protocol_errors() {
        let host = Mock::new(|name, _| match name {
            "completion" => Ok(json!({"completion": {"values": ["x"]}})),
            "resource:file:///a" => Ok(json!({"base64": "!!not base64!!"})),
            other => Err(format!("unexpected {other}")),
        });
        let payload = mcp_payload(rpc(
            9,
            "completion/complete",
            json!({"ref": {"type": "ref/prompt", "name": "greet"}, "argument": {"name": "who", "value": "a"}}),
        ));
        let out = run("mcp.server.handle", payload, &host).unwrap();
        assert_eq!(out["response"]["result"]["completion"]["values"][0], "x");
        assert_eq!(
            host.calls.lock()[0].1,
            json!({"reference": {"type": "ref/prompt", "name": "greet"},
                   "argument": {"name": "who", "value": "a"}, "context": {}})
        );

        let bad = run(
            "mcp.server.handle",
            mcp_payload(rpc(10, "resources/read", json!({"uri": "file:///a"}))),
            &host,
        )
        .unwrap();
        assert_eq!(bad["response"]["error"]["code"], -32603);
        assert_eq!(bad["response"]["error"]["message"], "Resource read failed");

        let missing = run(
            "mcp.server.handle",
            {
                let mut p = mcp_payload(rpc(
                    11,
                    "completion/complete",
                    json!({"ref": {"type": "ref/resource", "uri": "file:///a"}, "argument": {"name": "x", "value": ""}}),
                ));
                p["registered_handlers"] = json!([]);
                p
            },
            &host,
        )
        .unwrap();
        assert_eq!(
            missing["response"]["error"]["message"],
            "Completion provider failed"
        );
    }

    #[test]
    fn mcp_rejects_malformed_payloads_and_needs_a_host_for_callbacks() {
        let host = Mock::new(|_, _| Ok(Value::Null));
        assert!(
            run("mcp.server.handle", json!({"handle": mcp_server()}), &host)
                .unwrap_err()
                .contains("requires request")
        );
        let mut payload = mcp_payload(rpc(1, "tools/list", json!({})));
        payload["registered_handlers"] = json!([1]);
        assert!(run("mcp.server.handle", payload, &host)
            .unwrap_err()
            .contains("registered_handlers"));
        // The call needs the server handle; a catalog in the call itself is not read.
        for op in ["mcp.server.handle", "mcp.server.serve_stdio"] {
            let missing = run(
                op,
                json!({"request": rpc(1, "tools/list", json!({}))}),
                &host,
            )
            .unwrap_err();
            assert!(missing.contains("needs a string handle"), "{op}: {missing}");
            let unknown = run(op, json!({"handle": "mcp_server_missing"}), &host).unwrap_err();
            assert!(
                unknown.contains("Invalid MCP server handle"),
                "{op}: {unknown}"
            );
        }
        let mut payload = mcp_payload(rpc(1, "tools/list", json!({})));
        payload["tools"] = json!([{"name": "inline-only"}]);
        let listed = run("mcp.server.handle", payload, &host).unwrap();
        let names: Vec<_> = listed["response"]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].clone())
            .collect();
        assert_eq!(names, [json!("echo")]);
        // Plain ish_invoke_json: a callback is needed but no host is attached.
        let request = rpc(2, "tools/call", json!({"name": "echo", "arguments": {}}));
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "mcp.server.handle",
            &mcp_payload(request).to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], false);
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("ish_ffi_call_with_handlers"));
        // ...but listing works through the plain path.
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "mcp.server.handle",
            &mcp_payload(rpc(3, "tools/list", json!({}))).to_string(),
        ))
        .unwrap();
        assert_eq!(response["ok"], true, "{response}");
    }

    #[test]
    fn a2a_send_routes_calls_the_recipient_and_reports_routing_failures() {
        let log = create("a2a.create");
        ish_invoke_json(
            "a2a.endpoint.register",
            &json!({"handle": log, "name": "bob"}).to_string(),
        );
        let host = Mock::new(|name, message| {
            assert_eq!(name, "bob");
            Ok(json!({"saw": message["payload"]}))
        });
        let message = json!({"sender": "ann", "recipient": "bob", "action": "query", "payload": {"q": 1}, "message_id": "m1", "correlation_id": null, "timestamp": 1.0});
        let sent = run(
            "a2a.message.send",
            json!({"handle": log, "message": message}),
            &host,
        )
        .unwrap();
        assert_eq!(
            sent,
            json!({"status": "dispatched", "result": {"saw": {"q": 1}}})
        );
        let history: Value = serde_json::from_str(&ish_invoke_json(
            "a2a.history",
            &json!({"handle": log}).to_string(),
        ))
        .unwrap();
        assert_eq!(history["data"]["messages"].as_array().unwrap().len(), 1);

        let unknown = run(
            "a2a.message.send",
            json!({"handle": log, "message": {"sender":"ann","recipient":"nobody","action":"query","payload":null,"message_id":"m1","correlation_id":null,"timestamp":1.0}}),
            &host,
        )
        .unwrap();
        assert_eq!(unknown["status"], "unknown_recipient");
        assert_eq!(host.names().len(), 1);

        let unregistered = run(
            "a2a.message.send",
            json!({"handle": log, "message": message, "registered_handlers": ["carol"]}),
            &host,
        )
        .unwrap_err();
        assert!(unregistered.contains("no callback registered for A2A endpoint 'bob'"));
        assert_eq!(host.names().len(), 1);

        let failing = Mock::new(|_, _| Err("endpoint down".into()));
        assert_eq!(
            run(
                "a2a.message.send",
                json!({"handle": log, "message": message}),
                &failing
            )
            .unwrap_err(),
            "endpoint down"
        );
        assert!(run(
            "a2a.message.send",
            json!({"handle": "nope", "message": message}),
            &host
        )
        .unwrap_err()
        .contains("Invalid A2A log handle"));
        assert!(run("a2a.message.send", json!({"handle": log}), &host)
            .unwrap_err()
            .contains("requires a message"));
        let plain: Value = serde_json::from_str(&ish_invoke_json(
            "a2a.message.send",
            &json!({"handle": log, "message": message}).to_string(),
        ))
        .unwrap();
        assert_eq!(plain["ok"], false);
    }

    #[test]
    fn a_host_function_of_mcp_or_a2a_is_handed_an_object_or_not_called() {
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let server = mcp_server();
        for method in ["tools/call", "prompts/get"] {
            let name = if method == "tools/call" {
                "echo"
            } else {
                "greet"
            };
            let before = host.names().len();
            for arguments in [json!([1]), json!("text"), json!(1), Value::Null] {
                let request = rpc(1, method, json!({"name": name, "arguments": arguments}));
                run(
                    "mcp.server.handle",
                    json!({"request": request, "handle": server}),
                    &host,
                )
                .unwrap();
                assert_eq!(host.names().len(), before, "{method} {arguments}");
            }
            let request = rpc(1, method, json!({"name": name}));
            run(
                "mcp.server.handle",
                json!({"request": request, "handle": server}),
                &host,
            )
            .unwrap();
        }
        let log = create("a2a.create");
        ish_invoke_json(
            "a2a.endpoint.register",
            &json!({"handle": log, "name": "bob"}).to_string(),
        );
        for message in [json!([1]), json!("text"), Value::Null] {
            run(
                "a2a.message.send",
                json!({"handle": log, "message": message}),
                &host,
            )
            .unwrap_err();
        }
        run(
            "a2a.message.send",
            json!({"handle": log, "message": {"sender": "ann", "recipient": "bob", "payload": [1]}}),
            &host,
        )
        .unwrap();
        let calls = host.calls.lock();
        assert_eq!(calls.len(), 3);
        for (name, args) in calls.iter() {
            assert!(args.is_object(), "{name}: {args}");
        }
    }

    #[test]
    fn a2a_send_refuses_two_functions_of_one_name() {
        let response: Value = serde_json::from_str(&ish_invoke_json("a2a.create", "{}")).unwrap();
        let log = response["data"]["handle"].as_str().unwrap().to_owned();
        ish_invoke_json(
            "a2a.endpoint.register",
            &json!({"handle": log, "name": "bob"}).to_string(),
        );
        let host = Mock::new(|_, _| Ok(json!("ok")));
        let message = json!({"sender": "ann", "recipient": "bob", "payload": null});
        let refused = run(
            "a2a.message.send",
            json!({"handle": log, "message": message, "registered_handlers": ["carol", "bob", "carol"]}),
            &host,
        )
        .unwrap_err();
        assert_eq!(refused, "Duplicate tool name: carol");
        assert!(host.names().is_empty());
        let history: Value = serde_json::from_str(&ish_invoke_json(
            "a2a.history",
            &json!({"handle": log}).to_string(),
        ))
        .unwrap();
        assert_eq!(history["data"]["messages"], json!([]));
    }

    #[test]
    fn a2a_send_stops_when_history_is_full() {
        let response: Value = serde_json::from_str(&ish_invoke_json(
            "a2a.create",
            &json!({"max_bytes": 20}).to_string(),
        ))
        .unwrap();
        let log = response["data"]["handle"].as_str().unwrap().to_owned();
        ish_invoke_json(
            "a2a.endpoint.register",
            &json!({"handle": log, "name": "bob"}).to_string(),
        );
        let host = Mock::new(|_, _| Ok(json!("ok")));
        // A message larger than the byte limit cannot be recorded, so Rust never dispatches it.
        let message = json!({"sender": "ann", "recipient": "bob", "action": "query", "payload": "this message is too large", "message_id": "m1", "correlation_id": null, "timestamp": 1.0});
        let full = run(
            "a2a.message.send",
            json!({"handle": log, "message": message}),
            &host,
        )
        .unwrap();
        assert_eq!(full["status"], "history_full");
        assert!(host.names().is_empty());
    }

    #[test]
    fn unknown_operations_are_not_host_operations() {
        let host = Mock::new(|_, _| Ok(Value::Null));
        let catalog: Value =
            serde_json::from_str(include_str!("../../schemas/operation-schemas.json")).unwrap();
        // Every catalog operation, and names that are close to a host operation's.
        let mut names: Vec<String> = catalog["operations"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for op in HOST_OPERATIONS {
            let family = op.rsplit_once('.').unwrap().0;
            names.extend([
                format!("{op}.unknown"),
                format!("{op}_unknown"),
                format!("{family}.unknown"),
                op[..op.len() - 1].to_owned(),
            ]);
        }
        names.extend([String::new(), "unknown.operation".to_owned()]);
        for name in names {
            let taken = dispatch(&name, &json!({}), global_registry(), &host).is_some();
            assert_eq!(taken, HOST_OPERATIONS.contains(&name.as_str()), "{name}");
        }
        for op in HOST_OPERATIONS {
            assert!(dispatch(op, &json!({}), global_registry(), &host).is_some());
        }
        assert!(host.names().is_empty());
    }

    /// A stdio host: the read handler hands out `chunks` in order (then end of input) and every
    /// written line is recorded; other handlers answer `answer`.
    fn stdio_host(
        chunks: Vec<&'static [u8]>,
        answer: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    ) -> Mock {
        let queue = Mutex::new(std::collections::VecDeque::from(chunks));
        Mock::new(move |name, args| match name {
            STDIO_READ => Ok(json!(queue
                .lock()
                .pop_front()
                .map(|c| base64::engine::general_purpose::STANDARD.encode(c))
                .unwrap_or_default())),
            STDIO_WRITE => Ok(Value::Null),
            _ => answer(name, args),
        })
    }

    fn written(host: &Mock) -> Vec<Value> {
        host.calls
            .lock()
            .iter()
            .filter(|(name, _)| name == STDIO_WRITE)
            .map(|(_, args)| {
                let line = args["data"].as_str().unwrap();
                assert!(line.ends_with('\n'));
                serde_json::from_str(line.trim_end()).unwrap()
            })
            .collect()
    }

    fn stdio_payload(extra: Value) -> Value {
        let mut payload = mcp_payload(Value::Null);
        payload.as_object_mut().unwrap().remove("request");
        payload["registered_handlers"] = json!([STDIO_READ, STDIO_WRITE, "tool:echo"]);
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        payload
    }

    #[test]
    fn stdio_frames_lines_strips_cr_skips_blank_lines_and_answers_each_request() {
        let host = stdio_host(
            vec![
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\r\n\n  \n{\"jsonrpc\":\"2.0\",\"id\":2,",
                b"\"method\":\"tools/call\",\"params\":{\"name\":\"echo\",\"arguments\":{\"x\":1}}}\nnot json\n",
                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}",
            ],
            |_, args| Ok(json!(format!("saw {args}"))),
        );
        let out = run("mcp.server.serve_stdio", stdio_payload(json!({})), &host).unwrap();
        assert_eq!(out, json!({"messages": 4}));
        let lines = written(&host);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(
            lines[0]["result"]["tools"].as_array().unwrap().len(),
            1,
            "first descriptor of a name wins"
        );
        assert_eq!(lines[1]["id"], 2);
        assert!(lines[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("saw {\"x\":1}"));
        assert_eq!(lines[2]["error"]["code"], -32700);
    }

    #[test]
    fn stdio_answers_overlong_and_non_utf8_lines_with_parse_errors_and_keeps_serving() {
        let host = stdio_host(
            vec![
                b"0123456789abcdef\n\xff\xfe\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n",
            ],
            |_, _| Ok(Value::Null),
        );
        let out = run(
            "mcp.server.serve_stdio",
            stdio_payload(json!({"max_line_bytes": 40})),
            &host,
        );
        assert_eq!(out.unwrap(), json!({"messages": 3}));
        let host = stdio_host(
            vec![b"0123456789abcdef0123456789abcdef0123456789abcdef\n{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n"],
            |_, _| Ok(Value::Null),
        );
        let out = run(
            "mcp.server.serve_stdio",
            stdio_payload(json!({"max_line_bytes": 40})),
            &host,
        )
        .unwrap();
        assert_eq!(out, json!({"messages": 1}));
        let lines = written(&host);
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert!(lines[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("max_line_bytes (40)"));
        assert_eq!(lines[1]["id"], 3);
        let bad = run(
            "mcp.server.serve_stdio",
            stdio_payload(json!({"max_line_bytes": 0})),
            &host,
        );
        assert!(bad.unwrap_err().contains("max_line_bytes"));
    }

    #[test]
    fn stdio_needs_a_host_and_fails_on_a_failing_reader() {
        let error = run("mcp.server.serve_stdio", stdio_payload(json!({})), &NoHost).unwrap_err();
        assert!(error.contains("ish_ffi_call_with_handlers"));
        let host = Mock::new(|name, _| match name {
            STDIO_READ => Err("disk gone".into()),
            _ => Ok(Value::Null),
        });
        let error = run("mcp.server.serve_stdio", stdio_payload(json!({})), &host).unwrap_err();
        assert!(error.contains("disk gone"));
    }

    /// Without a host read handler the process's standard input is read on a thread: when that
    /// thread cannot start, the serve call fails with the error instead of panicking.
    #[test]
    fn stdio_fails_when_the_input_thread_cannot_start() {
        let host = stdio_host(Vec::new(), |_, _| Ok(Value::Null));
        let _refused = crate::ffi::test_pause::refuse_threads("ish-stdio-input");
        let payload = stdio_payload(json!({"registered_handlers": [STDIO_WRITE, "tool:echo"]}));
        let error = run("mcp.server.serve_stdio", payload, &host).unwrap_err();
        assert_eq!(error, "failed to start ish-stdio-input thread: refused");
    }

    /// Standard input fed by a test: each read takes the next item (a dropped sender is end of input)
    /// and announces itself first.
    struct FedInput {
        reading: std::sync::mpsc::Sender<()>,
        items: std::sync::mpsc::Receiver<std::io::Result<&'static [u8]>>,
    }

    impl std::io::Read for FedInput {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.reading.send(());
            let Ok(item) = self.items.recv() else {
                return Ok(0);
            };
            let bytes = item?;
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    type Feed = std::sync::mpsc::Sender<std::io::Result<&'static [u8]>>;

    fn fed_input() -> (Feed, std::sync::mpsc::Receiver<()>, Arc<SharedInput>) {
        let (feed, items) = std::sync::mpsc::channel();
        let (reading, started) = std::sync::mpsc::channel();
        let input = SharedInput::new(FedInput { reading, items });
        (feed, started, input)
    }

    struct Cancellable {
        host: Mock,
        cancelled: std::sync::atomic::AtomicBool,
    }

    impl HostCall for Cancellable {
        fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
            self.host.call(name, args)
        }

        fn cancelled(&self) -> bool {
            self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    const PING: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";

    fn process_input_payload() -> Value {
        stdio_payload(json!({"registered_handlers": [STDIO_WRITE]}))
    }

    #[test]
    fn stdio_input_a_cancelled_call_was_waiting_for_goes_to_the_next_call() {
        let (feed, started, input) = fed_input();
        let waiting = Cancellable {
            host: stdio_host(Vec::new(), |_, _| Ok(Value::Null)),
            cancelled: false.into(),
        };
        std::thread::scope(|scope| {
            let call = scope.spawn(|| {
                mcp_server_serve_stdio(process_input_payload(), &waiting, Arc::clone(&input))
            });
            started.recv().unwrap();
            waiting
                .cancelled
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(call.join().unwrap().unwrap_err(), CANCELLED);
        });
        // The read the cancelled call started is still blocked; the client's next message ends it.
        feed.send(Ok(PING)).unwrap();
        drop(feed);
        let next = stdio_host(Vec::new(), |_, _| Ok(Value::Null));
        let out = mcp_server_serve_stdio(process_input_payload(), &next, input).unwrap();
        assert_eq!(out, json!({"messages": 1}));
        assert_eq!(written(&next)[0]["id"], 7);
    }

    #[test]
    fn stdio_read_errors_fail_the_call_and_interrupted_reads_are_retried() {
        let (feed, _started, input) = fed_input();
        feed.send(Err(std::io::ErrorKind::Interrupted.into()))
            .unwrap();
        feed.send(Ok(PING)).unwrap();
        feed.send(Err(std::io::Error::other("disk gone"))).unwrap();
        drop(feed);
        let host = stdio_host(Vec::new(), |_, _| Ok(Value::Null));
        let error = mcp_server_serve_stdio(process_input_payload(), &host, input).unwrap_err();
        assert_eq!(error, "reading standard input failed: disk gone");
        assert_eq!(written(&host)[0]["id"], 7);
    }
}

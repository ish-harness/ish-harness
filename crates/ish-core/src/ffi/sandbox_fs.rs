use super::{handles::UniversalHandleRegistry, next_handle};
use crate::caps::coding_tools::{coding_tool_catalog, ToolSelection};
use crate::caps::Sandbox;
use crate::sandbox::{LocalSandbox, ProcessLimits, SandboxNetworkPolicy};
use serde_json::{json, Value};
use std::time::Duration;

const MAX_PAGE_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGE_OUTPUT_CHARS: usize = 1_000_000;
const DEFAULT_FETCH_TIMEOUT_SECONDS: u64 = 15;
/// `sandbox.execute`'s timeout when neither the call nor `sandbox.create` sets one.
const DEFAULT_EXECUTE_TIMEOUT_SECONDS: f64 =
    crate::sandbox::DEFAULT_SANDBOX_COMMAND_TIMEOUT_SECONDS;
const DEFAULT_FETCH_MAX_REDIRECTS: usize = 5;
const MAX_FETCH_REDIRECTS: usize = 20;
const DEFAULT_FETCH_USER_AGENT: &str = "Mozilla/5.0 (compatible; IshHarness/0.1)";

struct FetchPageOptions {
    timeout: Duration,
    max_redirects: usize,
    user_agent: String,
    max_response_bytes: u64,
    allow_private_hosts: bool,
}

impl Default for FetchPageOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_FETCH_TIMEOUT_SECONDS),
            max_redirects: DEFAULT_FETCH_MAX_REDIRECTS,
            user_agent: DEFAULT_FETCH_USER_AGENT.to_string(),
            max_response_bytes: MAX_PAGE_RESPONSE_BYTES,
            allow_private_hosts: false,
        }
    }
}

pub(super) fn optional_nonnegative_usize(
    args: &Value,
    name: &str,
    default: usize,
) -> Result<usize, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| {
                super::invalid_argument(format!("{name} must be a non-negative integer"))
            }),
    }
}

/// An optional list of strings (`null` or absent is the empty list).
fn optional_string_list(args: &Value, name: &str) -> Result<Vec<String>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    super::invalid_argument(format!("{name} must be a list of strings"))
                })
            })
            .collect(),
        Some(_) => Err(super::invalid_argument(format!(
            "{name} must be a list of strings"
        ))),
    }
}

/// Refuses `op` on a sandbox created with `read_only: true`: read-only mode leaves the workspace
/// unchanged and runs no command, whichever operation is asked (the tools and the direct calls).
fn refuse_when_read_only(
    reg: &UniversalHandleRegistry,
    handle: &str,
    op: &str,
) -> Result<(), String> {
    if reg
        .sandbox_execution
        .get(handle)
        .is_some_and(|execution| execution.read_only)
    {
        return Err(super::coded_error(
            "permission_denied",
            format!("{op} is not available: the sandbox is in read-only mode"),
        ));
    }
    Ok(())
}

/// The folder a session's turn works in, in the fixed payload of its sandbox tools.
pub(super) const WORKING_DIR: &str = "working_dir";
/// The session of that turn, beside it: a tool whose task has no owner works in this session's sandbox and never in the
/// one of the work outside sessions.
pub(super) const OF_SESSION: &str = "of_session";

/// Whether the tool of `operation` takes paths of, or starts in, the working folder.
pub(super) fn works_in_folder(operation: &str) -> bool {
    matches!(
        operation,
        "sandbox.bash"
            | "sandbox.read"
            | "sandbox.edit"
            | "sandbox.write"
            | "sandbox.grep"
            | "sandbox.glob"
            | "sandbox.ls"
            | "sandbox.delete"
    )
}

/// `sandbox` in the working folder its tool's fixed payload names.
fn in_folder(sandbox: Sandbox, folder: Option<&Value>) -> Result<Sandbox, String> {
    match folder.and_then(Value::as_str) {
        Some(folder) => sandbox.with_working_dir(folder),
        None => Ok(sandbox),
    }
}

/// Run one of the agent's built-in tools against `sandbox` with the model-facing argument parsing
/// ish-caps owns: the same code path as a model's call to that tool. The answer is `{output}`; a
/// `read` of an image also carries `parts` (its text, then the image), which the `read` tool's
/// descriptor hands to the model (`result_parts_field`).
fn run_coding_tool(sandbox: Sandbox, tool: &str, args: &Value) -> Result<Value, String> {
    let mut arguments = args.clone();
    let mut sandbox = sandbox;
    let mut session = None;
    if let Some(object) = arguments.as_object_mut() {
        object.remove("handle");
        if let Some(Value::String(id)) = object.remove(OF_SESSION) {
            session = Some(id);
        }
        // Set by the run when its output-folder reader is not called `read`: the omission
        // marker names it.
        if let Some(Value::String(reader)) = object.remove("output_reader") {
            sandbox = sandbox.with_output_reader_name(reader);
        }
        sandbox = in_folder(sandbox, object.remove(WORKING_DIR).as_ref())?;
        // `sandbox.glob`'s pattern defaults to every file, as in 0.2.0.
        if tool == "glob" && object.get("pattern").is_none_or(Value::is_null) {
            object.insert("pattern".into(), json!("*"));
        }
    }
    let mounted = sandbox.coding_tools(&ToolSelection {
        read_only_mode: false,
        ls: true,
        eval_code: false,
        delete: false,
        grep: true,
        glob: true,
    });
    let backend = mounted
        .tools
        .into_iter()
        .find(|backend| backend.name() == tool)
        .ok_or_else(|| crate::ffi::invalid_argument(format!("Unknown sandbox tool '{tool}'")))?;
    // The call runs on the shared runtime: it keeps what the session gives its tools, the owner (the session) and the
    // run of the jobs it starts, and whoever watches what its command prints.
    let reach = crate::caps::session_reach::carried();
    let owner = crate::caps::jobs::current_job_owner().or(session.as_deref().map(Into::into));
    let run = crate::caps::jobs::current_job_run();
    let masker = crate::caps::jobs::current_run_masker();
    let live = crate::caps::live_output::current();
    let separate = sandbox.separate().is_some();
    // A local file tool is at work on a blocking thread, which aborting this call would leave writing in the folder
    // after the run is over: the call's token is handed to the tool, which stops at its next safe point, and the
    // call is waited for. A `bash` command, and a call of a separate sandbox, is aborted.
    let file = !separate && tool != "bash";
    let cancel = file.then(super::call_cancellation).flatten();
    if tool != "bash" || separate {
        let cancellation = cancel.clone();
        let call = async move {
            let context = ish_data_plane::tool_backend::ToolCallContext {
                source_data: None,
                cancellation: cancellation.as_ref(),
                trace_id: None,
                parent_span_id: None,
            };
            let work = backend.call_parts(arguments, context);
            let Some(token) = cancellation.as_ref() else {
                return work.await;
            };
            // A thread stuck in the file system is given up, as any call that outlives a cancel is.
            let given_up = async {
                token.cancelled().await;
                tokio::time::sleep(crate::engine::batch::CANCELLED_CALL_GRACE).await;
            };
            tokio::select! {
                biased;
                done = work => done,
                () = given_up => Err(ish_data_plane::tool_backend::ToolCallError::Recoverable(
                    super::OPERATION_CANCELLED.to_string(),
                )),
            }
        };
        let call = crate::caps::jobs::with_job_owner(
            owner,
            crate::caps::jobs::with_job_run(
                run,
                crate::caps::jobs::with_output_masker(
                    masker,
                    crate::caps::live_output::with_live_output(live, call),
                ),
            ),
        );
        let call = crate::caps::session_reach::within(reach, call);
        let done = if file {
            let done = super::with_call_cancellation(None, || {
                super::run_on_shared_ffi_runtime_no_enter(call)
            });
            // As an aborted call answers, once nothing of this one is at work any more.
            if cancel.is_some_and(|token| token.is_cancelled()) {
                return Err(super::OPERATION_CANCELLED.to_string());
            }
            done
        } else {
            super::run_on_shared_ffi_runtime_no_enter(call)
        };
        let output = done?.map_err(|error| match error {
            // What ends the run: there is no sandbox to be had.
            ish_data_plane::tool_backend::ToolCallError::Fatal(message) if separate => {
                let reason =
                    ish_data_plane::tool_backend::ToolCallError::sandbox_unavailable_reason(
                        &message,
                    );
                super::coded_error(
                    crate::caps::backend::SANDBOX_UNAVAILABLE,
                    reason.unwrap_or(&message),
                )
            }
            ish_data_plane::tool_backend::ToolCallError::Recoverable(message)
            | ish_data_plane::tool_backend::ToolCallError::RecoverableObservation(message)
            | ish_data_plane::tool_backend::ToolCallError::NotStarted(message)
            | ish_data_plane::tool_backend::ToolCallError::Fatal(message) => message,
        })?;
        let text = output
            .parts
            .iter()
            .filter_map(|part| match part {
                ish_data_plane::types::MessagePart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let has_image = output
            .parts
            .iter()
            .any(|part| matches!(part, ish_data_plane::types::MessagePart::Image { .. }));
        return Ok(if has_image {
            json!({"output": text, "parts": output.parts})
        } else {
            json!({"output": text})
        });
    }
    let call = crate::caps::jobs::with_job_owner(
        owner,
        crate::caps::jobs::with_job_run(
            run,
            crate::caps::jobs::with_output_masker(
                masker,
                crate::caps::live_output::with_live_output(live, async move {
                    backend.call(arguments).await
                }),
            ),
        ),
    );
    let call = crate::caps::session_reach::within(reach, call);
    let output = super::run_on_shared_ffi_runtime_no_enter(call)??;
    Ok(json!({"output": output}))
}

fn optional_nonnegative_u64(
    args: &Value,
    name: &str,
    default: Option<u64>,
) -> Result<Option<u64>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            super::invalid_argument(format!("{name} must be a non-negative integer"))
        }),
    }
}

fn html_to_text(html: &str) -> String {
    let mut text = html.to_string();
    for tag in ["script", "style", "noscript", "svg", "nav", "footer"] {
        let pattern = format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}\s*>");
        if let Ok(re) = regex::Regex::new(&pattern) {
            text = re.replace_all(&text, " ").into_owned();
        }
    }
    if let Ok(re) = regex::Regex::new(r"(?is)<h[1-6]\b[^>]*>") {
        text = re.replace_all(&text, "\n# ").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"(?is)</h[1-6]\s*>") {
        text = re.replace_all(&text, "\n").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"(?is)<(?:br|p|div|li|section|article|tr)\b[^>]*>") {
        text = re.replace_all(&text, "\n").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"(?is)</(?:p|div|li|section|article|tr)\s*>") {
        text = re.replace_all(&text, "\n").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"(?s)<!--.*?-->") {
        text = re.replace_all(&text, " ").into_owned();
    }
    if let Ok(re) = regex::Regex::new(r"(?s)<[^>]*>") {
        text = re.replace_all(&text, " ").into_owned();
    }
    text = decode_html_entities(&text);
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let heading = line.starts_with("# ");
            let body = line.split_whitespace().collect::<Vec<_>>().join(" ");
            if heading {
                format!("# {}", body.trim_start_matches('#').trim())
            } else {
                body
            }
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_html_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Dropping the returned future (a cancelled run) ends the connection and the wait for it.
async fn fetch_page_text(
    url: &str,
    max_chars: usize,
    options: &FetchPageOptions,
) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let mut response = get_with_validated_redirects(parsed, options).await?;
    if !response.status().is_success() {
        return Err(format!("HTTP status {}", response.status()));
    }
    let too_large = || format!("response exceeds {} bytes", options.max_response_bytes);
    if response
        .content_length()
        .is_some_and(|length| length > options.max_response_bytes)
    {
        return Err(too_large());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ish_data_plane::http_wire::error_chain_text(&error))?
    {
        if (bytes.len() + chunk.len()) as u64 > options.max_response_bytes {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    let charset = content_type
        .split(';')
        .find_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            name.eq_ignore_ascii_case("charset")
                .then(|| value.trim().trim_matches(['"', '\'']))
        })
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    let (body, _, _) = charset.decode(&bytes);
    let cleaned = if content_type.contains("html") || body.trim_start().starts_with('<') {
        html_to_text(&body)
    } else {
        body.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let truncated = cleaned.chars().count() > max_chars;
    let output = if truncated {
        format!(
            "{}\n\n[Content truncated at {max_chars} characters]",
            cleaned.chars().take(max_chars).collect::<String>()
        )
    } else if cleaned.is_empty() {
        "(Empty page content)".to_string()
    } else {
        cleaned
    };
    Ok(output)
}

/// [`super::ssrf::validate_target`] with the name lookup, which cannot be stopped, off this task
/// and waited for at most `timeout`.
async fn validated_target(
    url: reqwest::Url,
    allow_private_hosts: bool,
    timeout: Duration,
) -> Result<super::ssrf::ValidatedHttpTarget, String> {
    let host = url.host_str().unwrap_or("").to_string();
    let lookup =
        tokio::task::spawn_blocking(move || super::ssrf::validate_target(url, allow_private_hosts));
    match tokio::time::timeout(timeout, lookup).await {
        Ok(Ok(target)) => target,
        Ok(Err(_)) => Err("the host name lookup failed".into()),
        Err(_) => Err(format!(
            "Could not resolve URL host '{host}' within {} s",
            timeout.as_secs_f64()
        )),
    }
}

async fn get_with_validated_redirects(
    mut url: reqwest::Url,
    options: &FetchPageOptions,
) -> Result<reqwest::Response, String> {
    let timeout = options.timeout;
    for redirect_count in 0..=options.max_redirects {
        let target = validated_target(url, options.allow_private_hosts, timeout).await?;
        let client = super::ssrf::pin_builder(
            ish_models::transport::client_builder()?
                .timeout(timeout)
                .user_agent(&options.user_agent)
                .redirect(reqwest::redirect::Policy::none()),
            &target,
        )
        .build()
        .map_err(|error| ish_data_plane::http_wire::error_chain_text(&error))?;
        let response = client
            .get(target.url.clone())
            .send()
            .await
            .map_err(|error| ish_data_plane::http_wire::error_chain_text(&error))?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
            return Ok(response);
        };
        if redirect_count == options.max_redirects {
            return Err(format!(
                "maximum redirect count ({}) exceeded",
                options.max_redirects
            ));
        }
        let location = location.to_str().map_err(|error| error.to_string())?;
        // The next round validates the new target and pins its client to the addresses found.
        url = target
            .url
            .join(location)
            .map_err(|error| format!("invalid redirect URL: {error}"))?;
    }
    Err("maximum redirect count exceeded".into())
}

/// The sandbox of `handle` when it is not a folder of this machine.
fn separate_of(
    reg: &UniversalHandleRegistry,
    handle: &str,
) -> Option<crate::caps::backend::SeparateSandbox> {
    reg.sandboxes.get(handle)?.separate().cloned()
}

/// The sandbox of `handle` as a folder of this machine, for `op`, which works on nothing else.
fn local_of(reg: &UniversalHandleRegistry, handle: &str, op: &str) -> Result<LocalSandbox, String> {
    let sandbox = reg
        .sandboxes
        .get(handle)
        .ok_or_else(|| crate::ffi::invalid_argument("Invalid sandbox handle"))?;
    let local = sandbox.local_for(op);
    local
        .cloned()
        .map_err(|error| super::coded_error("not_implemented", error))
}

/// A sandbox refusal (a path outside the sandbox root) is `permission_denied`, for every SDK.
///
/// Read from the text: the sandbox types answer a plain text, so a code cannot travel with it without a change of
/// their error type. `texts_a_code_is_read_from` pins the texts.
pub(super) fn sandbox_error_code(error: String) -> String {
    if error.starts_with("Access denied") {
        super::coded_error("permission_denied", error)
    } else {
        error
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "sandbox.create"
            | "sandbox.read_file"
            | "sandbox.read"
            | "sandbox.write"
            | "sandbox.edit"
            | "sandbox.bash"
            | "sandbox.write_file"
            | "sandbox.edit_file"
            | "sandbox.upload_files"
            | "sandbox.download_files"
            | "sandbox.delete"
            | "sandbox.ls"
            | "sandbox.glob"
            | "sandbox.grep"
            | "sandbox.tools"
            | "sandbox.eval_expression"
            | "sandbox.execute"
            | "sandbox.process.execute"
            | "sandbox.process.options"
            | "sandbox.process.format"
            | "web.fetch_page"
            | "web.tools"
    ) {
        return None;
    }

    if matches!(
        op,
        "sandbox.read_file"
            | "sandbox.write_file"
            | "sandbox.edit_file"
            | "sandbox.delete"
            | "sandbox.execute"
            | "sandbox.process.execute"
    ) {
        let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
        if let Some(sandbox) = separate_of(reg, handle) {
            let allowed = if op == "sandbox.read_file" {
                Ok(())
            } else {
                refuse_when_read_only(reg, handle, op)
            };
            let default_timeout = reg
                .sandbox_execution
                .get(handle)
                .map_or(DEFAULT_EXECUTE_TIMEOUT_SECONDS, |e| e.default_timeout);
            return Some(allowed.and_then(|()| {
                super::separate_sandbox::dispatch(op, args, sandbox, default_timeout)
            }));
        }
    }

    Some((|| match op {
        "sandbox.upload_files" | "sandbox.download_files" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            if op == "sandbox.upload_files" {
                refuse_when_read_only(reg, handle, op)?;
            }
            let sandbox = reg.sandboxes.get(handle).map(|sandbox| sandbox.clone());
            let sandbox = sandbox.ok_or_else(|| crate::ffi::invalid_argument("Invalid sandbox handle"))?;
            super::separate_sandbox::files(op, args, sandbox)
        }
        "sandbox.create" => {
            let read_only = optional_bool(args, "read_only")?.unwrap_or(false);
            if let Some(sandbox) = super::separate_sandbox::create(args, read_only, reg)? {
                let execution = SandboxExecution::from_args(args)?;
                let id = next_handle("sb");
                let mut answer =
                    super::separate_sandbox::created(&sandbox, execution.default_timeout);
                answer["handle"] = json!(id);
                reg.sandboxes.insert(id.clone(), sandbox.into());
                reg.sandbox_execution.insert(id, execution);
                return Ok(answer);
            }
            let root = match args.get("root_dir") {
                None | Some(Value::Null) => ".",
                Some(Value::String(root)) => root.as_str(),
                Some(_) => return Err(super::invalid_argument("root_dir must be a string")),
            };
            // The root is a directory (created when missing); a file there is the caller's mistake.
            if std::path::Path::new(root).is_file() {
                return Err(super::invalid_argument(format!(
                    "root_dir must be a directory, but '{root}' is a file"
                )));
            }
            // Settings for the commands this sandbox's agent tools run; unset keeps Rust's
            // default (a 30 second timeout, no CPU or memory limit; 0 also means no limit).
            let defaults = crate::sandbox::SandboxCommandDefaults {
                default_timeout: super::overrides::positive_f64(args, "default_timeout")?,
                max_cpu_seconds: super::overrides::nonnegative_u64(args, "max_cpu_seconds")?,
                max_memory_bytes: super::overrides::nonnegative_u64(args, "max_memory_bytes")?,
            };
            let execution = SandboxExecution::from_args(args)?;
            let isolated = optional_bool(args, "isolated")?.unwrap_or(false);
            let secret_env_vars = optional_string_list(args, "secret_env_vars")?;
            let id = next_handle("sb");
            let mut sandbox = LocalSandbox::new(root)
                .with_command_defaults(defaults)
                .with_isolated(isolated)
                .with_secret_env_vars(secret_env_vars);
            if execution.kernel_isolation {
                // An agent's `bash` runs as `sandbox.execute` does.
                sandbox = confined(&sandbox, Some(execution.network))
                    .with_command_limits(execution.limits());
            }
            let kernel_backend = sandbox.kernel_isolation_backend();
            let root_dir = sandbox.root_dir.to_string_lossy().into_owned();
            let limits = execution.limits();
            let resolved = json!({
                "handle": id,
                "kernel_isolation_backend": kernel_backend,
                "root_dir": root_dir,
                "working_dir": root_dir,
                "default_timeout": execution.default_timeout,
                "max_cpu_seconds": limits.cpu_time_seconds,
                "max_memory_bytes": limits.memory_bytes,
            });
            reg.sandboxes.insert(id.clone(), sandbox.into());
            reg.sandbox_execution.insert(id, execution);
            Ok(resolved)
        }
        "sandbox.tools" => {
            let requested = args.get("tool").and_then(Value::as_str);
            let handle = args.get("handle").and_then(Value::as_str);
            if handle.is_some() && requested == Some("eval_code") {
                return Err(crate::ffi::invalid_argument(
                    "sandbox.tools handle cannot be combined with tool eval_code, which uses no sandbox",
                ));
            }
            if let Some(handle) = handle {
                if !reg.sandboxes.contains_key(handle) {
                    return Err(crate::ffi::invalid_argument(format!("Invalid sandbox handle '{handle}'")));
                }
            }
            let read_only = handle
                .and_then(|handle| reg.sandbox_execution.get(handle))
                .is_some_and(|execution| execution.read_only);
            let toggle = |name: &str| {
                args.get("tool_toggles")
                    .and_then(|toggles| toggles.get(name))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let selection = if requested == Some("eval_code") {
                ToolSelection {
                    eval_code: true,
                    ..ToolSelection::default()
                }
            } else {
                ToolSelection {
                    read_only_mode: read_only,
                    ls: toggle("ls"),
                    eval_code: toggle("eval_code"),
                    delete: toggle("delete"),
                    grep: toggle("grep"),
                    glob: toggle("glob"),
                }
            };
            let warnings = selection.refused();
            let mut tools = coding_tool_catalog(&selection);
            if requested == Some("eval_code") {
                tools.retain(|tool| tool["name"] == "eval_code");
            }
            // With a sandbox handle, each tool is bound to that sandbox through its base payload, but for the one
            // that runs no sandbox's code or files (`sandbox.eval_expression` takes `code` alone).
            if let Some(handle) = handle {
                for tool in tools.iter_mut().filter(|tool| tool["operation"] != "sandbox.eval_expression") {
                    if let Some(object) = tool.as_object_mut() {
                        let base = object.entry("base_payload").or_insert_with(|| json!({}));
                        if let Some(base) = base.as_object_mut() {
                            base.insert("handle".into(), json!(handle));
                        }
                    }
                }
            }
            let mut answer = json!({"tools": tools});
            if !warnings.is_empty() {
                answer["warnings"] = json!(warnings);
            }
            Ok(answer)
        }
        "sandbox.bash" | "sandbox.read" | "sandbox.edit" | "sandbox.write" | "sandbox.grep"
        | "sandbox.glob" | "sandbox.ls" => {
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let sb = reg
                .sandboxes
                .get(h)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid sandbox handle"))?
                .clone();
            let tool = match op {
                "sandbox.bash" => "bash",
                "sandbox.read" => "read",
                "sandbox.edit" => "edit",
                "sandbox.write" => "write",
                "sandbox.grep" => "grep",
                "sandbox.glob" => "glob",
                _ => "ls",
            };
            if !matches!(tool, "read" | "grep" | "glob") {
                refuse_when_read_only(reg, h, op)?;
            }
            run_coding_tool(sb, tool, args)
        }
        "sandbox.eval_expression" => {
            let code = args
                .get("code")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::ffi::invalid_argument("sandbox.eval_expression requires code"))?;
            Ok(json!({"output":crate::caps::safe_expression::evaluate(code)}))
        }
        "sandbox.process.options" => {
            let memory = args.get("max_memory_bytes").and_then(Value::as_i64);
            let cpu = args.get("max_cpu_seconds").and_then(Value::as_i64);
            if memory.is_some_and(|value| value < 0) {
                return Err(crate::ffi::invalid_argument("max_memory_bytes must be non-negative"));
            }
            if cpu.is_some_and(|value| value < 0) {
                return Err(crate::ffi::invalid_argument("max_cpu_seconds must be non-negative"));
            }
            let default_timeout = args
                .get("default_timeout")
                .and_then(Value::as_f64)
                .unwrap_or(30.0);
            let timeout_seconds = args
                .get("timeout_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(default_timeout);
            if !timeout_seconds.is_finite()
                || timeout_seconds < 0.0
                || timeout_seconds > (u64::MAX as f64 / 1000.0)
            {
                return Err(crate::ffi::invalid_argument("timeout_seconds must be finite and non-negative"));
            }
            let timeout_ms = (timeout_seconds * 1000.0).trunc() as u64;
            Ok(json!({
                "max_memory_bytes": memory.unwrap_or(512 * 1024 * 1024),
                "max_cpu_seconds": cpu.unwrap_or(15),
                "apply_memory_limit": memory.is_some_and(|value| value > 0),
                "apply_cpu_limit": cpu.is_some_and(|value| value > 0),
                "disable_memory_limit": memory == Some(0),
                "disable_cpu_limit": cpu == Some(0),
                "default_timeout": default_timeout,
                "timeout_ms": timeout_ms
            }))
        }
        "sandbox.process.format" => {
            let style = args
                .get("style")
                .and_then(Value::as_str)
                .unwrap_or("process");
            if style == "kernel_unavailable" {
                return Ok(
                    json!({"text":"Error: Kernel isolation is unavailable; refusing to run unrestricted."}),
                );
            }
            if let Some(error) = args.get("error_message").and_then(Value::as_str) {
                let text = if style == "local" {
                    format!("Error executing command: {error}")
                } else {
                    let error_type = args
                        .get("error_type")
                        .and_then(Value::as_str)
                        .unwrap_or("Exception");
                    format!("Execution Error: {error_type}: {error}")
                };
                return Ok(json!({"text": text}));
            }
            let stdout = args.get("stdout").and_then(Value::as_str).unwrap_or("");
            let stderr = args.get("stderr").and_then(Value::as_str).unwrap_or("");
            let code = args.get("exit_code").and_then(Value::as_i64).unwrap_or(0);
            let timeout = args
                .get("timeout_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(30.0);
            let timed_out = args
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let text = if style == "local" {
                if timed_out {
                    format!("Error: Command timed out after {timeout:?} seconds.")
                } else {
                    [
                        if stdout.is_empty() {
                            None
                        } else {
                            Some(stdout.to_string())
                        },
                        if stderr.is_empty() {
                            None
                        } else {
                            Some(format!("[stderr]: {stderr}"))
                        },
                        Some(format!("[exit_code: {code}]")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("\n")
                }
            } else if timed_out {
                format!("Error: Command timed out after {timeout:?} seconds.")
            } else {
                let combined = [stdout, stderr]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                if code != 0 {
                    format!(
                        "[Exit code {code}]\n{}",
                        if combined.is_empty() {
                            "(no output)"
                        } else {
                            &combined
                        }
                    )
                } else if !stderr.is_empty() {
                    combined
                } else if !stdout.is_empty() {
                    stdout.to_string()
                } else {
                    "(executed successfully with no output)".into()
                }
            };
            Ok(json!({"text":text}))
        }
        "web.tools" => Ok(json!({"tools": [
            {"name":"fetch_page","operation":"web.fetch_page","description":"Fetch a web page URL and extract clean text.","parameters":{"type":"object","properties":{"url":{"type":"string","format":"uri"},"max_chars":{"type":"integer","minimum":0,"maximum":1000000,"default":10000}},"required":["url"]},"result_text_field":"output","read_only":true,"mutates":false,"parallel_safe":true}
        ]})),
        "web.fetch_page" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let max_chars = match args.get("max_chars") {
                None | Some(Value::Null) => 10_000,
                Some(value) => value
                    .as_u64()
                    .filter(|value| *value <= MAX_PAGE_OUTPUT_CHARS as u64)
                    .ok_or_else(|| crate::ffi::invalid_argument("max_chars must be an integer from 0 to 1000000"))?
                    as usize,
            };
            // A number of seconds too large for a `Duration` is refused here, not met later.
            let timeout = match args.get("timeout_seconds") {
                None | Some(Value::Null) => Duration::from_secs(DEFAULT_FETCH_TIMEOUT_SECONDS),
                Some(value) => value
                    .as_f64()
                    .filter(|seconds| *seconds > 0.0)
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                    .ok_or_else(|| {
                        super::invalid_argument("timeout_seconds must be a positive finite number")
                    })?,
            };
            let max_redirects =
                optional_nonnegative_usize(args, "max_redirects", DEFAULT_FETCH_MAX_REDIRECTS)?;
            if max_redirects > MAX_FETCH_REDIRECTS {
                return Err(crate::ffi::invalid_argument(format!(
                    "max_redirects must be between 0 and {MAX_FETCH_REDIRECTS}"
                )));
            }
            let user_agent = match args.get("user_agent") {
                None | Some(Value::Null) => DEFAULT_FETCH_USER_AGENT.to_string(),
                Some(value) => value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| crate::ffi::invalid_argument("user_agent must be a non-empty string"))?,
            };
            let max_response_bytes = match args.get("max_response_bytes") {
                None | Some(Value::Null) => MAX_PAGE_RESPONSE_BYTES,
                Some(value) => value
                    .as_u64()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| crate::ffi::invalid_argument("max_response_bytes must be a positive integer"))?,
            };
            let allow_private_hosts = match args.get("allow_private_hosts") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err(crate::ffi::invalid_type("allow_private_hosts must be a boolean")),
            };
            let options = FetchPageOptions {
                timeout,
                max_redirects,
                user_agent,
                max_response_bytes,
                allow_private_hosts,
            };
            let requested_url = url.clone();
            let result = super::run_on_shared_ffi_runtime_no_enter(async move {
                fetch_page_text(&url, max_chars, &options).await
            })?;
            let output =
                result.unwrap_or_else(|error| format!("Error fetching {requested_url}: {error}"));
            Ok(json!({"output": output}))
        }
        "sandbox.read_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = local_of(reg, h, op)?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = optional_nonnegative_usize(args, "offset", 1)?;
            let limit = optional_nonnegative_usize(args, "limit", 2000)?;
            let out = sb.read_file(path, offset, limit)?;
            Ok(json!({"output": out}))
        }
        "sandbox.write_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = local_of(reg, h, op)?;
            refuse_when_read_only(reg, h, op)?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let out = sb.write_file(path, content)?;
            Ok(json!({"output": out}))
        }
        "sandbox.edit_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = local_of(reg, h, op)?;
            refuse_when_read_only(reg, h, op)?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let target = args.get("target").and_then(|v| v.as_str()).unwrap_or("");
            let repl = args
                .get("replacement")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let out = sb.edit_file(path, target, repl)?;
            Ok(json!({"output": out}))
        }
        "sandbox.delete" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = local_of(reg, h, op)?;
            refuse_when_read_only(reg, h, op)?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sb = match args.get(WORKING_DIR).and_then(Value::as_str) {
                Some(folder) => sb.with_working_dir(folder)?,
                None => sb,
            };
            Ok(json!({"output": sb.delete(path, recursive)?}))
        }
        "sandbox.process.execute" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            // (A copy, not kept locked while the command runs: a close must be able to end it.)
            let sb = local_of(reg, h, op)?;
            refuse_when_read_only(reg, h, op)?;
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            let sandbox_defaults = sb.command_defaults;
            let timeout_ms = optional_nonnegative_u64(
                args,
                "timeout_ms",
                Some((sandbox_defaults.timeout_seconds() * 1000.0) as u64),
            )?
            .expect("timeout default is present");
            let cpu_time_seconds = optional_nonnegative_u64(
                args,
                "cpu_time_seconds",
                sandbox_defaults.limits().cpu_time_seconds,
            )?;
            let memory_bytes = optional_nonnegative_u64(
                args,
                "memory_bytes",
                sandbox_defaults.limits().memory_bytes,
            )?;
            // A limit is strict (a limit that cannot be applied fails the command) unless the
            // caller passes `strict_cpu` / `strict_memory: false` for best-effort limits.
            let strict_cpu =
                optional_bool(args, "strict_cpu")?.unwrap_or(cpu_time_seconds.is_some());
            let strict_memory =
                optional_bool(args, "strict_memory")?.unwrap_or(memory_bytes.is_some());
            let limits = if args
                .get("process_sandbox")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ProcessLimits::process_sandbox(
                    cpu_time_seconds,
                    memory_bytes,
                    strict_cpu,
                    strict_memory,
                    args.get("disable_cpu_limit")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    args.get("disable_memory_limit")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
            } else {
                ProcessLimits {
                    cpu_time_seconds,
                    memory_bytes,
                    strict_cpu,
                    strict_memory,
                }
            };
            let timeout = Duration::from_millis(timeout_ms);
            // Unset: as the sandbox was created.
            let own = reg
                .sandbox_execution
                .get(h)
                .map(|entry| (entry.kernel_isolation, entry.network))
                .unwrap_or_default();
            let kernel = optional_bool(args, "kernel_isolation")?.unwrap_or(own.0);
            // Network access is opt-in for kernel-isolated commands.
            let network = optional_bool(args, "network")?.unwrap_or(own.1);
            let network = kernel.then_some(network);
            let result = run_process(&sb, command, timeout, limits, network)?;
            serde_json::to_value(result).map_err(|error| error.to_string())
        }
        "sandbox.execute" => {
            super::separate_sandbox::owner_of(args)?;
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            // (A copy, not kept locked while the command runs: a close must be able to end it.)
            let sb = local_of(reg, h, op)?;
            refuse_when_read_only(reg, h, op)?;
            let execution = reg
                .sandbox_execution
                .get(h)
                .map(|entry| entry.value().clone())
                .unwrap_or_default()
                .with_call_overrides(args)?;
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            let timeout_seconds = args
                .get("timeout")
                .and_then(Value::as_f64)
                .unwrap_or(execution.default_timeout);
            if !timeout_seconds.is_finite() || timeout_seconds <= 0.0 {
                return Err(crate::ffi::invalid_argument("timeout must be a positive finite number"));
            }
            let timeout = Duration::try_from_secs_f64(timeout_seconds)
                .map_err(|error| format!("Invalid timeout: {error}"))?;
            let network = if execution.kernel_isolation {
                Some(optional_bool(args, "network")?.unwrap_or(execution.network))
            } else {
                None
            };
            let result = run_process(&sb, command, timeout, execution.limits(), network)?;
            let output = if result.timed_out {
                format!("Error: Command timed out after {timeout_seconds} seconds.")
            } else {
                let mut parts = Vec::new();
                if !result.stdout.is_empty() {
                    parts.push(result.stdout);
                }
                if !result.stderr.is_empty() {
                    parts.push(format!("[stderr]: {}", result.stderr));
                }
                parts.push(format!("[exit_code: {}]", result.exit_code.unwrap_or(-1)));
                parts.join("\n")
            };
            Ok(json!({"output": output}))
        }
        _ => unreachable!("operation name was checked above"),
    })()
    .map_err(sandbox_error_code))
}

/// `sandbox` with its commands under kernel isolation, `network` saying whether they reach the network; `None`:
/// without it.
fn confined(sandbox: &LocalSandbox, network: Option<bool>) -> LocalSandbox {
    let Some(network) = network else {
        return sandbox.unconfined();
    };
    let mut settings = sandbox.confinement.as_deref().cloned().unwrap_or_default();
    settings.setting = "the sandbox's `kernel_isolation` and `network`".into();
    settings.network = if network {
        SandboxNetworkPolicy::Allow
    } else {
        SandboxNetworkPolicy::Deny
    };
    sandbox.clone().with_confinement(settings)
}

/// Run one shell command; `network` is `Some` for a kernel-isolated command. It runs as a task that a cancelled
/// token of the call (ish_ffi_call_with_completion_handlers) aborts, which stops the command.
fn run_process(
    sb: &LocalSandbox,
    command: &str,
    timeout: Duration,
    limits: ProcessLimits,
    network: Option<bool>,
) -> Result<crate::sandbox::ProcessExecution, String> {
    let sandbox = confined(sb, network);
    let command = command.to_string();
    super::run_on_shared_ffi_runtime_no_enter(async move {
        sandbox
            .execute_process_async(command, timeout, limits)
            .await
    })?
}

/// How `sandbox.execute` runs the commands of one sandbox: the `sandbox.create` options, with
/// Rust's defaults (30 s timeout, no limits, no kernel isolation).
#[derive(Clone, Debug)]
pub(crate) struct SandboxExecution {
    pub(crate) default_timeout: f64,
    process_sandbox: bool,
    max_cpu_seconds: Option<u64>,
    max_memory_bytes: Option<u64>,
    strict_cpu: Option<bool>,
    strict_memory: Option<bool>,
    kernel_isolation: bool,
    network: bool,
    /// Read-only mode: the sandbox's agent tools are `read`, `grep` and `glob` only.
    pub(crate) read_only: bool,
}

impl Default for SandboxExecution {
    fn default() -> Self {
        Self {
            default_timeout: DEFAULT_EXECUTE_TIMEOUT_SECONDS,
            process_sandbox: false,
            max_cpu_seconds: None,
            max_memory_bytes: None,
            strict_cpu: None,
            strict_memory: None,
            kernel_isolation: false,
            network: false,
            read_only: false,
        }
    }
}

impl SandboxExecution {
    fn from_args(args: &Value) -> Result<Self, String> {
        let default_timeout = match args.get("default_timeout") {
            None | Some(Value::Null) => DEFAULT_EXECUTE_TIMEOUT_SECONDS,
            Some(value) => value
                .as_f64()
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .ok_or_else(|| {
                    crate::ffi::invalid_argument("default_timeout must be a positive finite number")
                })?,
        };
        Ok(Self {
            default_timeout,
            process_sandbox: optional_bool(args, "process_sandbox")?.unwrap_or(false),
            max_cpu_seconds: optional_nonnegative_u64(args, "max_cpu_seconds", None)?,
            max_memory_bytes: optional_nonnegative_u64(args, "max_memory_bytes", None)?,
            strict_cpu: optional_bool(args, "strict_cpu")?,
            strict_memory: optional_bool(args, "strict_memory")?,
            kernel_isolation: optional_bool(args, "kernel_isolation")?.unwrap_or(false),
            network: optional_bool(args, "network")?.unwrap_or(false),
            read_only: optional_bool(args, "read_only")?.unwrap_or(false),
        })
    }

    /// These settings with the per-call ones of one `sandbox.execute` request laid over them: the members
    /// `sandbox.create` takes (`max_cpu_seconds`, `max_memory_bytes`, `process_sandbox`, `strict_cpu`,
    /// `strict_memory`, `kernel_isolation`, `network`), each replacing the sandbox's own when present.
    fn with_call_overrides(&self, args: &Value) -> Result<Self, String> {
        let mut settings = self.clone();
        if let Some(value) = optional_bool(args, "process_sandbox")? {
            settings.process_sandbox = value;
        }
        if let Some(value) = optional_nonnegative_u64(args, "max_cpu_seconds", None)? {
            settings.max_cpu_seconds = Some(value);
        }
        if let Some(value) = optional_nonnegative_u64(args, "max_memory_bytes", None)? {
            settings.max_memory_bytes = Some(value);
        }
        if let Some(value) = optional_bool(args, "strict_cpu")? {
            settings.strict_cpu = Some(value);
        }
        if let Some(value) = optional_bool(args, "strict_memory")? {
            settings.strict_memory = Some(value);
        }
        if let Some(value) = optional_bool(args, "kernel_isolation")? {
            settings.kernel_isolation = value;
        }
        Ok(settings)
    }

    /// The limits of each command. With `process_sandbox`, an unset limit is Rust's process
    /// sandbox default (best effort) and 0 disables it; otherwise only a positive limit applies.
    /// A limit the caller set is strict unless `strict_cpu` / `strict_memory` is false.
    fn limits(&self) -> ProcessLimits {
        let positive = |limit: Option<u64>| limit.filter(|value| *value > 0);
        let strict_cpu = self
            .strict_cpu
            .unwrap_or(positive(self.max_cpu_seconds).is_some());
        let strict_memory = self
            .strict_memory
            .unwrap_or(positive(self.max_memory_bytes).is_some());
        if self.process_sandbox {
            ProcessLimits::process_sandbox(
                positive(self.max_cpu_seconds),
                positive(self.max_memory_bytes),
                strict_cpu,
                strict_memory,
                self.max_cpu_seconds == Some(0),
                self.max_memory_bytes == Some(0),
            )
        } else {
            ProcessLimits {
                cpu_time_seconds: positive(self.max_cpu_seconds),
                memory_bytes: positive(self.max_memory_bytes),
                strict_cpu,
                strict_memory,
            }
        }
    }
}

fn optional_bool(args: &Value, field: &str) -> Result<Option<bool>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(crate::ffi::invalid_type(format!(
            "{field} must be a boolean"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ffi::handles::UniversalHandleRegistry;
    use std::fs;

    #[test]
    fn process_format_owns_host_error_and_unavailable_messages() {
        let registry = UniversalHandleRegistry::default();
        let process = dispatch(
            "sandbox.process.format",
            &json!({"style":"process", "error_type":"OSError", "error_message":"permission denied"}),
            &registry,
        ).unwrap().unwrap();
        assert_eq!(
            process["text"],
            "Execution Error: OSError: permission denied"
        );

        let local = dispatch(
            "sandbox.process.format",
            &json!({"style":"local", "error_message":"permission denied"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(local["text"], "Error executing command: permission denied");

        let kernel = dispatch(
            "sandbox.process.format",
            &json!({"style":"kernel_unavailable"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            kernel["text"],
            "Error: Kernel isolation is unavailable; refusing to run unrestricted."
        );
    }

    #[test]
    fn process_execute_operation_runs_in_the_registered_sandbox() {
        let root = std::env::temp_dir().join(format!("ish-ffi-process-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let handle = created["handle"].as_str().unwrap();
        #[cfg(unix)]
        let command = "pwd; printf shared";
        #[cfg(windows)]
        let command = "echo shared";
        let result = dispatch(
            "sandbox.process.execute",
            &json!({"handle": handle, "command": command, "timeout_ms": 2000}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(result["stdout"].as_str().unwrap().contains("shared"));
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["exit_code"], 0);
        let process_sandbox = dispatch(
            "sandbox.process.execute",
            &json!({
                "handle": handle,
                "command": command,
                "timeout_ms": 2000,
                "process_sandbox": true
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(process_sandbox["stdout"]
            .as_str()
            .unwrap()
            .contains("shared"));
        assert_eq!(process_sandbox["exit_code"], 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_execute_rejects_negative_or_fractional_limits() {
        let root =
            std::env::temp_dir().join(format!("ish-ffi-process-limit-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let handle = created["handle"].as_str().unwrap();
        for (field, value) in [
            ("timeout_ms", json!(-1)),
            ("cpu_time_seconds", json!(-1)),
            ("memory_bytes", json!(-1)),
            ("timeout_ms", json!(1.5)),
            ("cpu_time_seconds", json!(1.5)),
            ("memory_bytes", json!(1.5)),
        ] {
            let error = dispatch(
                "sandbox.process.execute",
                &json!({"handle": handle, "command": "true", field: value}),
                &registry,
            )
            .expect("operation is handled")
            .unwrap_err();
            assert!(error.contains(&format!("{field} must be a non-negative integer")));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_options_owns_python_seconds_to_milliseconds_conversion() {
        let registry = UniversalHandleRegistry::default();
        let options = dispatch(
            "sandbox.process.options",
            &json!({"default_timeout": 1.2349, "timeout_seconds": 0.5}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(options["default_timeout"], 1.2349);
        assert_eq!(options["timeout_ms"], 500);

        let limits = dispatch(
            "sandbox.process.options",
            &json!({"max_cpu_seconds": 5, "max_memory_bytes": 0}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(limits["apply_cpu_limit"], true);
        assert_eq!(limits["apply_memory_limit"], false);
        assert_eq!(limits["disable_cpu_limit"], false);
        assert_eq!(limits["disable_memory_limit"], true);

        let error = dispatch(
            "sandbox.process.options",
            &json!({"timeout_seconds": -0.1}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error,
            crate::ffi::invalid_argument("timeout_seconds must be finite and non-negative")
        );
    }

    #[test]
    fn read_file_rejects_negative_limits_instead_of_defaulting() {
        let root =
            std::env::temp_dir().join(format!("ish-ffi-read-limit-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("sample.txt"), "one\ntwo\n").unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let handle = created["handle"].as_str().unwrap();
        let error = dispatch(
            "sandbox.read_file",
            &json!({"handle": handle, "path": "sample.txt", "limit": -1}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error,
            super::super::invalid_argument("limit must be a non-negative integer")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn kernel_process_execution_uses_backend_or_fails_closed() {
        let root = std::env::temp_dir().join(format!("ish-ffi-kernel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let backend = created["kernel_isolation_backend"].as_str();
        let result = dispatch(
            "sandbox.process.execute",
            &json!({
                "handle": created["handle"],
                "command": "echo kernel-ready",
                "timeout_ms": 3000,
                "kernel_isolation": true,
                "network": false
            }),
            &registry,
        )
        .unwrap();
        match backend {
            Some(name) => {
                let result = result.unwrap();
                assert_eq!(result["isolation_backend"], name);
                assert!(result["stdout"].as_str().unwrap().contains("kernel-ready"));
                assert_eq!(result["timed_out"], false);
            }
            None => assert!(result.unwrap_err().contains("refusing to run unrestricted")),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn process_execute_operation_enforces_timeout() {
        let root = std::env::temp_dir().join(format!("ish-ffi-timeout-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let result = dispatch(
            "sandbox.process.execute",
            &json!({"handle": created["handle"], "command": "sleep 5", "timeout_ms": 50}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["timed_out"], true);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandbox_tools_bind_each_tool_to_the_given_handle() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch("sandbox.create", &json!({"root_dir": "."}), &registry)
            .unwrap()
            .unwrap();
        let handle = created["handle"].as_str().unwrap();
        let catalog = dispatch("sandbox.tools", &json!({"handle": handle}), &registry)
            .unwrap()
            .unwrap();
        let tools = catalog["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        assert!(tools
            .iter()
            .all(|tool| tool["base_payload"]["handle"] == handle));
        // Without toggles the catalog is the `coding` set.
        let names = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["bash", "read", "edit", "write"]);
        // The expression evaluator runs in no sandbox: in a list it is not bound, and asked for alone it takes none.
        let listed = dispatch(
            "sandbox.tools",
            &json!({"handle": handle, "tool_toggles": {"eval_code": true}}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let eval = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "eval_code")
            .unwrap();
        assert!(eval["base_payload"].get("handle").is_none());
        let refused = dispatch(
            "sandbox.tools",
            &json!({"handle": handle, "tool": "eval_code"}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            refused.contains("cannot be combined with tool eval_code"),
            "{refused}"
        );
        let unbound = dispatch("sandbox.tools", &json!({}), &registry)
            .unwrap()
            .unwrap();
        assert!(unbound["tools"][0]["base_payload"].get("handle").is_none());
        let missing = dispatch("sandbox.tools", &json!({"handle": "sb-missing"}), &registry)
            .unwrap()
            .unwrap_err();
        assert!(missing.contains("Invalid sandbox handle"));
    }

    #[test]
    fn sandbox_tool_catalog_is_rust_owned_and_complete() {
        let registry = UniversalHandleRegistry::default();
        let catalog = dispatch("sandbox.tools", &json!({}), &registry)
            .unwrap()
            .unwrap();
        let tools = catalog["tools"].as_array().unwrap();
        let names = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["bash", "read", "edit", "write"]);
        let operations = tools
            .iter()
            .map(|tool| tool["operation"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            operations,
            [
                "sandbox.bash",
                "sandbox.read",
                "sandbox.edit",
                "sandbox.write"
            ]
        );
        assert!(tools.iter().all(|tool| {
            tool["operation"].is_string()
                && tool["description"].is_string()
                && tool["parameters"].is_object()
        }));
        let toggled = dispatch(
            "sandbox.tools",
            &json!({"tool_toggles": {"ls": true, "eval_code": true, "delete": true, "grep": true, "glob": true, "planner": true}}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let toggled = toggled["tools"].as_array().unwrap();
        let toggled_ops = toggled
            .iter()
            .map(|tool| tool["operation"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            toggled_ops,
            [
                "sandbox.bash",
                "sandbox.read",
                "sandbox.edit",
                "sandbox.write",
                "sandbox.grep",
                "sandbox.glob",
                "sandbox.ls",
                "sandbox.delete",
                "sandbox.eval_expression"
            ]
        );
        assert_eq!(toggled[7]["base_payload"]["recursive"], true);
        let eval_tool = dispatch("sandbox.tools", &json!({"tool":"eval_code"}), &registry)
            .unwrap()
            .unwrap();
        assert_eq!(
            eval_tool["tools"][0]["operation"],
            "sandbox.eval_expression"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_execute_operation_returns_shared_text_result() {
        let root = std::env::temp_dir().join(format!("ish-ffi-execute-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let result = dispatch(
            "sandbox.execute",
            &json!({"handle": created["handle"], "command": "echo shared"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(result["output"].as_str().unwrap().contains("shared"));
        assert!(result["output"]
            .as_str()
            .unwrap()
            .contains("[exit_code: 0]"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandbox_create_owns_execute_defaults_and_limits() {
        let root = std::env::temp_dir().join(format!("ish-ffi-exec-opts-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let registry = UniversalHandleRegistry::default();
        let plain = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(plain["default_timeout"], 30.0);
        assert_eq!(plain["max_cpu_seconds"], Value::Null);
        assert_eq!(plain["max_memory_bytes"], Value::Null);
        let process = dispatch(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy(), "process_sandbox": true, "max_memory_bytes": 0, "default_timeout": 0.5}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(process["default_timeout"], 0.5);
        assert_eq!(process["max_cpu_seconds"], 15);
        assert_eq!(process["max_memory_bytes"], Value::Null);
        let slept = dispatch(
            "sandbox.execute",
            &json!({"handle": process["handle"], "command": "sleep 5"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert!(
            slept["output"]
                .as_str()
                .unwrap()
                .contains("timed out after 0.5"),
            "{slept}"
        );
        for bad in [
            json!({"default_timeout": 0}),
            json!({"max_cpu_seconds": -1}),
            json!({"strict_cpu": "yes"}),
        ] {
            let mut args = bad.clone();
            args["root_dir"] = json!(root.to_string_lossy());
            assert!(
                dispatch("sandbox.create", &args, &registry)
                    .unwrap()
                    .is_err(),
                "{bad}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn page_text_extraction_removes_boilerplate_and_decodes_entities() {
        let text = html_to_text(
            "<nav>menu</nav><h1>Title &amp; Notes</h1><p>Hello&nbsp;world</p><script>secret()</script>",
        );
        assert_eq!(text, "# Title & Notes\nHello world");
    }

    #[test]
    fn web_fetch_page_operation_returns_bounded_extracted_text() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let body = "<html><nav>menu</nav><h1>Shared</h1><p>Rust fetch</p></html>";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let result = dispatch(
            "web.fetch_page",
            &json!({"url": format!("http://{address}/page"), "max_chars": 8, "allow_private_hosts": true}),
            &UniversalHandleRegistry::default(),
        )
        .unwrap()
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            result["output"],
            "# Shared\n\n[Content truncated at 8 characters]"
        );
    }

    #[test]
    fn web_fetch_rejects_private_targets_by_default() {
        for url in [
            "http://127.0.0.1:80/",
            "http://169.254.169.254/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            let result = dispatch(
                "web.fetch_page",
                &json!({"url":url}),
                &UniversalHandleRegistry::default(),
            )
            .unwrap()
            .unwrap();
            assert!(
                result["output"]
                    .as_str()
                    .unwrap()
                    .contains("non-public address"),
                "private target was not rejected: {url}"
            );
        }
    }

    /// The model's call to `fetch_page` cannot carry the host's settings: a member its schema does
    /// not declare (`allow_private_hosts`, the byte, time and redirect limits, the user agent) is
    /// refused with an error the model reads, and every private address form is refused before any
    /// connection is made.
    #[test]
    fn fetch_page_tool_call_cannot_reach_a_private_address() {
        use std::net::TcpListener;

        // A stub server on loopback: the test fails if anything connects to it.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let registry = UniversalHandleRegistry::default();
        let descriptor = dispatch("web.tools", &json!({}), &registry)
            .unwrap()
            .unwrap()["tools"][0]
            .clone();
        assert_eq!(descriptor["name"], "fetch_page");
        let tool = crate::ffi::json_operation_tool(&descriptor, &[]).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let call = |arguments: Value| runtime.block_on(tool.call(arguments));
        let url = format!("http://127.0.0.1:{port}/");
        for (member, value) in [
            ("allow_private_hosts", json!(true)),
            ("max_response_bytes", json!(u64::MAX)),
            ("timeout_seconds", json!(1e9)),
            ("max_redirects", json!(20)),
            ("user_agent", json!("x")),
            ("handle", json!("other")),
        ] {
            let mut arguments = json!({"url": url});
            arguments[member] = value;
            let error = call(arguments).unwrap_err();
            assert!(
                error.starts_with("Invalid arguments for 'fetch_page': unknown parameter")
                    && error.contains(&format!("'{member}'"))
                    && error.contains("- url (string, required)"),
                "{member}: {error}"
            );
        }
        // The SDK helper that builds an operation tool's payload applies the same rule.
        let request: Value = serde_json::from_str(&crate::ffi::ish_invoke_json(
            "tool.operation.request",
            &json!({"tool": descriptor, "arguments": {"url": url, "allow_private_hosts": true}})
                .to_string(),
        ))
        .unwrap();
        assert_eq!(request["ok"], false);
        assert!(
            request["error"]
                .as_str()
                .unwrap()
                .contains("unknown parameter 'allow_private_hosts'"),
            "{request}"
        );

        for target in [
            format!("http://127.0.0.1:{port}/"),
            format!("http://localhost:{port}/"),
            format!("http://2130706433:{port}/"),
            format!("http://0x7f000001:{port}/"),
            format!("http://0x7f.0.0.1:{port}/"),
            format!("http://0177.0.0.1:{port}/"),
            format!("http://127.1:{port}/"),
            format!("http://[::ffff:127.0.0.1]:{port}/"),
            format!("http://[::ffff:7f00:1]:{port}/"),
            format!("http://[::1]:{port}/"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://2852039166/latest/meta-data/".to_string(),
            "http://[::ffff:a9fe:a9fe]/latest/meta-data/".to_string(),
        ] {
            let output = call(json!({"url": target})).unwrap();
            assert!(
                output.contains("non-public address"),
                "private target was fetched: {target}: {output}"
            );
        }
        match listener.accept() {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("a private address was contacted: {other:?}"),
        }
    }

    /// An agent whose sandbox tools are operations (every SDK) gets the image when `read` opens
    /// one: the text line, then the image part, as `ish code` gives it.
    #[test]
    fn read_tool_of_a_sandbox_hands_an_image_to_the_model() {
        use ish_data_plane::types::MessagePart;
        const PNG: [u8; 70] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96,
            248, 95, 15, 0, 2, 135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let root = temp_root("read-image");
        fs::write(root.join("shot.png"), PNG).unwrap();
        fs::write(root.join("notes.txt"), "plain\n").unwrap();
        // The operation tool runs its operation on the shared registry, as a host's agent does.
        let registry = crate::ffi::handles::global_registry();
        let h = create_sandbox(registry, &root, json!({}));
        let answer = call(
            registry,
            "sandbox.read",
            json!({"handle": h, "path": "shot.png"}),
        )
        .unwrap();
        assert!(
            answer["output"].as_str().unwrap().contains("image/png"),
            "{answer}"
        );
        assert_eq!(answer["parts"][1]["type"], "image");
        let text = call(
            registry,
            "sandbox.read",
            json!({"handle": h, "path": "notes.txt"}),
        )
        .unwrap();
        assert_eq!(text.get("parts"), None);

        let catalog = call(registry, "sandbox.tools", json!({"handle": h})).unwrap();
        let descriptor = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "read")
            .unwrap()
            .clone();
        let tool = crate::ffi::json_operation_tool(&descriptor, &[]).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let context = || ish_data_plane::tool_backend::ToolCallContext {
            source_data: None,
            cancellation: None,
            trace_id: None,
            parent_span_id: None,
        };
        let output = runtime
            .block_on(tool.call_parts(json!({"path": "shot.png"}), context()))
            .unwrap();
        assert_eq!(output.parts.len(), 2, "{:?}", output.parts);
        assert!(
            matches!(&output.parts[0], MessagePart::Text { text } if text.contains("image/png"))
        );
        assert!(matches!(
            &output.parts[1],
            MessagePart::Image { media_type, .. } if media_type == "image/png"
        ));
        let output = runtime
            .block_on(tool.call_parts(json!({"path": "notes.txt"}), context()))
            .unwrap();
        assert!(
            matches!(&output.parts[..], [MessagePart::Text { text }] if text.contains("plain"))
        );
        crate::ffi::ish_invoke_json("handle.close", &json!({"handle": h}).to_string());
        let _ = fs::remove_dir_all(root);
    }

    /// A cancelled call stops waiting for the page at once; the fetch's own timeout is not waited
    /// out.
    #[test]
    fn a_cancelled_page_fetch_returns_and_ends_its_connection() {
        use std::io::Read;
        use std::net::TcpListener;
        // A loopback server that accepts and never answers. The fetch may take 600 s; the server gives up
        // after 60 s without the connection's end.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let cancel = token.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            cancel.cancel();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            // The request, then the end; a reset is an end too.
            let mut request = Vec::new();
            match stream.read_to_end(&mut request) {
                Ok(_) => true,
                Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
            }
        });
        let result = super::super::with_call_cancellation(Some(token), || {
            dispatch(
                "web.fetch_page",
                &json!({"url": format!("http://{address}/"), "allow_private_hosts": true, "timeout_seconds": 600}),
                &UniversalHandleRegistry::default(),
            )
            .unwrap()
        });
        assert_eq!(result.unwrap_err(), "operation cancelled");
        assert!(server.join().unwrap(), "the fetch went on after its cancel");
    }

    #[test]
    fn web_fetch_refuses_a_timeout_no_duration_can_hold() {
        let fetch = |timeout: Value| {
            dispatch(
                "web.fetch_page",
                &json!({"url": "file:///nowhere", "timeout_seconds": timeout}),
                &UniversalHandleRegistry::default(),
            )
            .unwrap()
        };
        for timeout in [json!(1e20), json!(f64::MAX), json!(0), json!("5")] {
            assert_eq!(
                fetch(timeout).unwrap_err(),
                super::super::invalid_argument("timeout_seconds must be a positive finite number")
            );
        }
        // Large but representable is a limit like any other: the URL is what is refused.
        let answer = fetch(json!(1e19)).unwrap();
        assert!(answer["output"]
            .as_str()
            .unwrap()
            .starts_with("Error fetching file:///nowhere:"));
    }

    #[test]
    fn web_fetch_rejects_private_redirect_location_before_requesting_it() {
        let source = reqwest::Url::parse("http://example.com/start").unwrap();
        let redirect = super::super::ssrf::validate_redirect(
            &source,
            reqwest::StatusCode::FOUND,
            "http://127.0.0.1:12345/private",
            false,
        );
        assert!(redirect.unwrap_err().contains("non-public address"));
        for location in [
            "http://0x7f000001/",
            "http://2130706433/",
            "//169.254.169.254/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/",
            "http://localhost:12345/",
        ] {
            let redirect = super::super::ssrf::validate_redirect(
                &source,
                reqwest::StatusCode::FOUND,
                location,
                false,
            );
            assert!(
                redirect.unwrap_err().contains("non-public address"),
                "{location}"
            );
        }
    }

    fn create_sandbox(
        registry: &UniversalHandleRegistry,
        root: &std::path::Path,
        extra: Value,
    ) -> String {
        let mut args = json!({"root_dir": root.to_string_lossy()});
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        let created = dispatch("sandbox.create", &args, registry)
            .unwrap()
            .unwrap();
        created["handle"].as_str().unwrap().to_string()
    }

    fn call(registry: &UniversalHandleRegistry, op: &str, args: Value) -> Result<Value, String> {
        dispatch(op, &args, registry).expect("operation is routed")
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("ish-ffi-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn sandbox_write_read_and_edit_operations_use_the_agent_tools() {
        let root = temp_root("tools-files");
        let registry = UniversalHandleRegistry::default();
        let h = create_sandbox(&registry, &root, json!({}));
        let wrote = call(
            &registry,
            "sandbox.write",
            json!({"handle": h, "path": "a/b.txt", "content": "one\ntwo\nthree\n"}),
        )
        .unwrap();
        assert!(wrote["output"].is_string());
        assert_eq!(
            fs::read_to_string(root.join("a/b.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        let read = call(
            &registry,
            "sandbox.read",
            json!({"handle": h, "path": "a/b.txt"}),
        )
        .unwrap();
        assert!(
            read["output"].as_str().unwrap().contains("2\ttwo")
                || read["output"].as_str().unwrap().contains("two")
        );
        let paged = call(
            &registry,
            "sandbox.read",
            json!({"handle": h, "path": "a/b.txt", "offset": 2, "limit": 1}),
        )
        .unwrap();
        let paged = paged["output"].as_str().unwrap();
        assert!(paged.contains("two") && !paged.contains("one"), "{paged}");
        call(
            &registry,
            "sandbox.edit",
            json!({"handle": h, "path": "a/b.txt", "edits": [
                {"old_string": "one", "new_string": "1"},
                {"old_string": "three", "new_string": "3"}
            ]}),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("a/b.txt")).unwrap(),
            "1\ntwo\n3\n"
        );
        let failed = call(
            &registry,
            "sandbox.edit",
            json!({"handle": h, "path": "a/b.txt", "edits": [{"old_string": "absent", "new_string": "x"}]}),
        )
        .unwrap_err();
        assert!(failed.contains("not found"), "{failed}");
        assert_eq!(
            fs::read_to_string(root.join("a/b.txt")).unwrap(),
            "1\ntwo\n3\n"
        );
        let missing_handle = call(
            &registry,
            "sandbox.read",
            json!({"handle": "sb-x", "path": "a"}),
        )
        .unwrap_err();
        assert!(missing_handle.contains("Invalid sandbox handle"));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_bash_operation_runs_in_the_workspace_with_timeout_and_cwd() {
        let root = temp_root("tools-bash");
        fs::create_dir_all(root.join("sub")).unwrap();
        let registry = UniversalHandleRegistry::default();
        let h = create_sandbox(&registry, &root, json!({}));
        let out = call(
            &registry,
            "sandbox.bash",
            json!({"handle": h, "command": "echo hi; pwd", "cwd": "sub"}),
        )
        .unwrap();
        let text = out["output"].as_str().unwrap();
        assert!(text.contains("hi") && text.contains("sub"), "{text}");
        let timed = call(
            &registry,
            "sandbox.bash",
            json!({"handle": h, "command": "sleep 5", "timeout": 0.3}),
        )
        .unwrap();
        assert!(
            timed["output"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("timed out"),
            "{timed}"
        );
        let empty = call(
            &registry,
            "sandbox.bash",
            json!({"handle": h, "command": "  "}),
        )
        .unwrap_err();
        assert!(empty.contains("command"));
        let _ = fs::remove_dir_all(root);
    }

    /// A model's call gets the same answer from the tool itself (`ish code`, a Rust host) and from the
    /// operation behind it (the SDKs), for every tool of the catalog.
    #[test]
    fn a_tool_call_is_answered_alike_directly_and_as_an_operation() {
        let root = temp_root("tools-alike");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/x.txt"), "alpha\nGamma\n").unwrap();
        fs::write(root.join("y.txt"), "gamma\n").unwrap();
        let handle = crate::ffi::ish_invoke_json(
            "sandbox.create",
            &json!({"root_dir": root.to_string_lossy()}).to_string(),
        );
        let handle: Value = serde_json::from_str(&handle).unwrap();
        let handle = handle["data"]["handle"].as_str().unwrap().to_string();
        let selection = ToolSelection {
            read_only_mode: false,
            ls: true,
            eval_code: true,
            delete: true,
            grep: true,
            glob: true,
        };
        let direct = LocalSandbox::new(root.to_str().unwrap())
            .coding_tools(&selection)
            .tools;
        let catalog = coding_tool_catalog(&selection);
        assert_eq!(direct.len(), catalog.len());
        let mut calls = vec![
            ("glob", json!({"pattern": "*.txt", "path": "docs"})),
            ("grep", json!({"pattern": "gamma", "case_sensitive": false})),
            ("grep", json!({"query": "Gamma", "file": "docs/x.txt"})),
            ("read", json!({"path": "y.txt", "file_path": "y.txt"})),
            ("read", json!({"path": "y.txt", "file_path": "docs/x.txt"})),
            (
                "edit",
                json!({"path": "y.txt", "old_string": "none", "new_string": "z"}),
            ),
        ];
        for descriptor in &catalog {
            let name = descriptor["name"].as_str().unwrap();
            calls.push((
                name,
                json!({"handle": "other", "allow_private_hosts": true}),
            ));
        }
        let mut refused = 0;
        for (name, arguments) in calls {
            let tool = direct.iter().find(|tool| tool.name() == name).unwrap();
            let mut descriptor = catalog.iter().find(|d| d["name"] == name).unwrap().clone();
            let mut base = json!({"handle": handle});
            if let Some(fixed) = descriptor["base_payload"].as_object() {
                base.as_object_mut().unwrap().extend(fixed.clone());
            }
            descriptor["base_payload"] = base;
            let operation = crate::ffi::json_operation_tool(&descriptor, &[]).unwrap();
            let run = |tool: std::sync::Arc<dyn ish_data_plane::tool_backend::ToolBackend>| {
                let arguments = arguments.clone();
                crate::ffi::run_on_shared_ffi_runtime_no_enter(
                    async move { tool.call(arguments).await },
                )
                .unwrap()
            };
            let (own, through) = (run(tool.clone()), run(operation));
            assert_eq!(own, through, "{name} {arguments}");
            if own.is_err_and(|error| error.contains("unknown parameter")) {
                refused += 1;
            }
        }
        assert_eq!(refused, catalog.len() + 1);
        crate::ffi::ish_invoke_json("sandbox.close", &json!({"handle": handle}).to_string());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sandbox_search_operations_take_pattern_and_path() {
        let root = temp_root("tools-search");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/x.txt"), "alpha\nGamma\n").unwrap();
        let registry = UniversalHandleRegistry::default();
        let h = create_sandbox(&registry, &root, json!({}));
        let grep = call(
            &registry,
            "sandbox.grep",
            json!({"handle": h, "pattern": "gamma", "path": "docs", "case_sensitive": false}),
        )
        .unwrap();
        assert!(
            grep["output"]
                .as_str()
                .unwrap()
                .contains("docs/x.txt:2: Gamma"),
            "{grep}"
        );
        let glob = call(
            &registry,
            "sandbox.glob",
            json!({"handle": h, "pattern": "*.txt", "path": "docs"}),
        )
        .unwrap();
        assert!(glob["output"].as_str().unwrap().contains("x.txt"));
        let all = call(
            &registry,
            "sandbox.glob",
            json!({"handle": h, "path": "docs"}),
        )
        .unwrap();
        assert!(all["output"].as_str().unwrap().contains("x.txt"));
        let ls = call(
            &registry,
            "sandbox.ls",
            json!({"handle": h, "path": "docs"}),
        )
        .unwrap();
        assert!(ls["output"].as_str().unwrap().contains("x.txt"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn read_only_sandbox_serves_read_grep_glob_and_refuses_the_rest() {
        let root = temp_root("tools-readonly");
        fs::write(root.join("f.txt"), "needle\n").unwrap();
        let registry = UniversalHandleRegistry::default();
        let h = create_sandbox(&registry, &root, json!({"read_only": true}));
        let catalog = call(
            &registry,
            "sandbox.tools",
            json!({"handle": h, "tool_toggles": {"ls": true, "delete": true, "eval_code": true}}),
        )
        .unwrap();
        let names: Vec<_> = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read", "grep", "glob"]);
        // The toggled tools it leaves out are named; without one there is nothing to say.
        let told = catalog["warnings"].to_string();
        for name in ["ls", "delete", "eval_code"] {
            assert!(told.contains(&format!("'{name}'")), "{name}: {told}");
        }
        let plain = call(&registry, "sandbox.tools", json!({"handle": h})).unwrap();
        assert!(plain.get("warnings").is_none(), "{plain}");
        assert!(call(
            &registry,
            "sandbox.read",
            json!({"handle": h, "path": "f.txt"})
        )
        .is_ok());
        assert!(call(
            &registry,
            "sandbox.grep",
            json!({"handle": h, "pattern": "needle"})
        )
        .is_ok());
        assert!(call(
            &registry,
            "sandbox.glob",
            json!({"handle": h, "pattern": "*"})
        )
        .is_ok());
        for (op, args) in [
            ("sandbox.bash", json!({"handle": h, "command": "touch g"})),
            (
                "sandbox.write",
                json!({"handle": h, "path": "g", "content": "x"}),
            ),
            (
                "sandbox.edit",
                json!({"handle": h, "path": "f.txt", "edits": [{"old_string": "needle", "new_string": "x"}]}),
            ),
            ("sandbox.delete", json!({"handle": h, "path": "f.txt"})),
            ("sandbox.ls", json!({"handle": h})),
            // The direct calls are refused too: read-only mode changes nothing and runs nothing.
            (
                "sandbox.write_file",
                json!({"handle": h, "path": "g", "content": "x"}),
            ),
            (
                "sandbox.edit_file",
                json!({"handle": h, "path": "f.txt", "target": "needle", "replacement": "x"}),
            ),
            (
                "sandbox.execute",
                json!({"handle": h, "command": "touch g"}),
            ),
            (
                "sandbox.process.execute",
                json!({"handle": h, "command": "touch g"}),
            ),
        ] {
            let error = call(&registry, op, args).unwrap_err();
            assert!(error.contains("read-only"), "{op}: {error}");
        }
        assert!(call(
            &registry,
            "sandbox.read_file",
            json!({"handle": h, "path": "f.txt"})
        )
        .is_ok());
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "needle\n");
        assert!(!root.join("g").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn isolated_sandbox_reads_outside_the_workspace_and_default_does_not() {
        let root = temp_root("tools-isolated");
        let outside = temp_root("tools-outside");
        fs::write(outside.join("o.txt"), "outside\n").unwrap();
        let target = outside.join("o.txt");
        let registry = UniversalHandleRegistry::default();
        let plain = create_sandbox(&registry, &root, json!({}));
        let isolated = create_sandbox(&registry, &root, json!({"isolated": true}));
        let refused = call(
            &registry,
            "sandbox.read",
            json!({"handle": plain, "path": target.to_string_lossy()}),
        );
        assert!(refused.is_err(), "{refused:?}");
        let allowed = call(
            &registry,
            "sandbox.read",
            json!({"handle": isolated, "path": target.to_string_lossy()}),
        )
        .unwrap();
        assert!(allowed["output"].as_str().unwrap().contains("outside"));
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[test]
    fn secret_env_vars_stay_out_of_the_shell() {
        let root = temp_root("tools-secret");
        const NAME: &str = "ISH_TEST_DECLARED_SECRET";
        // Setting it here would race the tests that run beside this one, so a child of this
        // test binary runs the test with it.
        if std::env::var_os(NAME).is_none() {
            let test = std::thread::current().name().unwrap().to_owned();
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact"])
                .env(NAME, "declared-secret-value")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let registry = UniversalHandleRegistry::default();
        let shown = |options: Value| {
            let h = create_sandbox(&registry, &root, options);
            let command = format!("echo \"[${{{NAME}:-unset}}]\"");
            let out = call(
                &registry,
                "sandbox.bash",
                json!({"handle": h, "command": command}),
            )
            .unwrap();
            out["output"].as_str().unwrap().to_string()
        };
        // The shell has it unless it is declared secret.
        let plain = shown(json!({"isolated": true}));
        assert!(!plain.contains("[unset]"), "{plain}");
        let hidden = shown(json!({"isolated": true, "secret_env_vars": [NAME]}));
        assert!(hidden.contains("[unset]"), "{hidden}");
        let bad = call_create_error(&registry, json!({"secret_env_vars": [1]}));
        assert!(bad.contains("secret_env_vars"));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)] // only `secret_env_vars_stay_out_of_the_shell` calls it
    fn call_create_error(registry: &UniversalHandleRegistry, args: Value) -> String {
        dispatch("sandbox.create", &args, registry)
            .unwrap()
            .unwrap_err()
    }
}

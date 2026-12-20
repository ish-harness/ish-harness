use super::{handles::UniversalHandleRegistry, next_handle};
use crate::sandbox::{LocalSandbox, ProcessLimits};
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

const MAX_PAGE_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGE_OUTPUT_CHARS: usize = 1_000_000;
const DEFAULT_FETCH_TIMEOUT_SECONDS: f64 = 15.0;
/// `sandbox.execute`'s timeout when neither the call nor `sandbox.create` sets one.
const DEFAULT_EXECUTE_TIMEOUT_SECONDS: f64 =
    crate::sandbox::DEFAULT_SANDBOX_COMMAND_TIMEOUT_SECONDS;
const DEFAULT_FETCH_MAX_REDIRECTS: usize = 5;
const MAX_FETCH_REDIRECTS: usize = 20;
const DEFAULT_FETCH_USER_AGENT: &str = "Mozilla/5.0 (compatible; IshHarness/0.1)";

struct FetchPageOptions {
    timeout_seconds: f64,
    max_redirects: usize,
    user_agent: String,
    max_response_bytes: u64,
    allow_private_hosts: bool,
}

impl Default for FetchPageOptions {
    fn default() -> Self {
        Self {
            timeout_seconds: DEFAULT_FETCH_TIMEOUT_SECONDS,
            max_redirects: DEFAULT_FETCH_MAX_REDIRECTS,
            user_agent: DEFAULT_FETCH_USER_AGENT.to_string(),
            max_response_bytes: MAX_PAGE_RESPONSE_BYTES,
            allow_private_hosts: false,
        }
    }
}

fn optional_nonnegative_usize(args: &Value, name: &str, default: usize) -> Result<usize, String> {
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

fn fetch_page_text(
    url: &str,
    max_chars: usize,
    options: &FetchPageOptions,
) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let mut response = blocking_get_with_validated_redirects(parsed, options)?;
    if !response.status().is_success() {
        return Err(format!("HTTP status {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > options.max_response_bytes)
    {
        return Err(format!(
            "response exceeds {} bytes",
            options.max_response_bytes
        ));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(options.max_response_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > options.max_response_bytes {
        return Err(format!(
            "response exceeds {} bytes",
            options.max_response_bytes
        ));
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

fn blocking_get_with_validated_redirects(
    mut url: reqwest::Url,
    options: &FetchPageOptions,
) -> Result<reqwest::blocking::Response, String> {
    for redirect_count in 0..=options.max_redirects {
        let target = super::ssrf::validate_target(url.clone(), options.allow_private_hosts)?;
        let client = super::ssrf::pin_blocking_builder(
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs_f64(options.timeout_seconds))
                .user_agent(&options.user_agent)
                // Environment-configured proxies can resolve the destination
                // themselves and bypass the address pinning below.
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none()),
            &target,
        )
        .build()
        .map_err(|error| error.to_string())?;
        let response = client
            .get(target.url.clone())
            .send()
            .map_err(|error| error.to_string())?;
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
        let status = response.status();
        // Validate scheme and resolve immediately, before the next request.
        // The next loop creates a client pinned to these newly resolved addresses.
        let next = super::ssrf::validate_redirect(
            &target.url,
            status,
            location,
            options.allow_private_hosts,
        )?;
        url = next.url;
    }
    Err("maximum redirect count exceeded".into())
}

/// A sandbox refusal (a path outside the sandbox root) is `permission_denied`, for every SDK.
fn sandbox_error_code(error: String) -> String {
    if error.starts_with("Access denied") {
        super::coded_error("permission_denied", error)
    } else if error.starts_with("process resource limits are unavailable") {
        // A platform without per-process resource limits (Windows) refuses a strict limit: the catalogued `not_implemented`.
        super::coded_error("not_implemented", error)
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
            | "sandbox.write_file"
            | "sandbox.edit_file"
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

    Some((|| match op {
        "sandbox.create" => {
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
            let id = next_handle("sb");
            let sandbox = LocalSandbox::new(root).with_command_defaults(defaults);
            let kernel_backend = sandbox.kernel_isolation_backend();
            let root_dir = sandbox.root_dir.to_string_lossy().into_owned();
            let limits = execution.limits();
            let resolved = json!({
                "handle": id,
                "kernel_isolation_backend": kernel_backend,
                "root_dir": root_dir,
                "default_timeout": execution.default_timeout,
                "max_cpu_seconds": limits.cpu_time_seconds,
                "max_memory_bytes": limits.memory_bytes,
            });
            reg.sandboxes.insert(id.clone(), sandbox);
            reg.sandbox_execution.insert(id, execution);
            Ok(resolved)
        }
        "sandbox.tools" => {
            let requested = args.get("tool").and_then(Value::as_str);
            let mut tools = LocalSandbox::agent_tool_catalog(true);
            if requested == Some("eval_code") {
                tools.retain(|tool| tool["name"] == "eval_code");
            } else {
                tools.retain(|tool| tool["name"] != "eval_code");
            }
            // With a sandbox handle, each tool is bound to that sandbox through its base payload.
            if let Some(handle) = args.get("handle").and_then(Value::as_str) {
                if !reg.sandboxes.contains_key(handle) {
                    return Err(format!("Invalid sandbox handle '{handle}'"));
                }
                for tool in &mut tools {
                    if let Some(object) = tool.as_object_mut() {
                        let base = object.entry("base_payload").or_insert_with(|| json!({}));
                        if let Some(base) = base.as_object_mut() {
                            base.insert("handle".into(), json!(handle));
                        }
                    }
                }
            }
            Ok(json!({"tools": tools}))
        }
        "sandbox.eval_expression" => {
            let code = args
                .get("code")
                .and_then(Value::as_str)
                .ok_or("sandbox.eval_expression requires code")?;
            Ok(json!({"output":crate::caps::safe_expression::evaluate(code)}))
        }
        "sandbox.process.options" => {
            let memory = args.get("max_memory_bytes").and_then(Value::as_i64);
            let cpu = args.get("max_cpu_seconds").and_then(Value::as_i64);
            if memory.is_some_and(|value| value < 0) {
                return Err("max_memory_bytes must be non-negative".into());
            }
            if cpu.is_some_and(|value| value < 0) {
                return Err("max_cpu_seconds must be non-negative".into());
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
                return Err("timeout_seconds must be finite and non-negative".into());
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
                    .ok_or("max_chars must be an integer from 0 to 1000000")?
                    as usize,
            };
            let timeout_seconds = match args.get("timeout_seconds") {
                None | Some(Value::Null) => DEFAULT_FETCH_TIMEOUT_SECONDS,
                Some(value) => value
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or("timeout_seconds must be a positive finite number")?,
            };
            let max_redirects =
                optional_nonnegative_usize(args, "max_redirects", DEFAULT_FETCH_MAX_REDIRECTS)?;
            if max_redirects > MAX_FETCH_REDIRECTS {
                return Err(format!(
                    "max_redirects must be between 0 and {MAX_FETCH_REDIRECTS}"
                ));
            }
            let user_agent = match args.get("user_agent") {
                None | Some(Value::Null) => DEFAULT_FETCH_USER_AGENT.to_string(),
                Some(value) => value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or("user_agent must be a non-empty string")?,
            };
            let max_response_bytes = match args.get("max_response_bytes") {
                None | Some(Value::Null) => MAX_PAGE_RESPONSE_BYTES,
                Some(value) => value
                    .as_u64()
                    .filter(|v| *v > 0)
                    .ok_or("max_response_bytes must be a positive integer")?,
            };
            let allow_private_hosts = match args.get("allow_private_hosts") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err("allow_private_hosts must be a boolean".into()),
            };
            let options = FetchPageOptions {
                timeout_seconds,
                max_redirects,
                user_agent,
                max_response_bytes,
                allow_private_hosts,
            };
            let requested_url = url.clone();
            let result = std::thread::Builder::new()
                .name("ish-fetch-page".to_string())
                .spawn(move || fetch_page_text(&url, max_chars, &options))
                .map_err(|error| format!("Could not start page fetch: {error}"))?
                .join()
                .map_err(|_| "Page fetch worker panicked".to_string())?;
            let output =
                result.unwrap_or_else(|error| format!("Error fetching {requested_url}: {error}"));
            Ok(json!({"output": output}))
        }
        "sandbox.read_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = optional_nonnegative_usize(args, "offset", 1)?;
            let limit = optional_nonnegative_usize(args, "limit", 2000)?;
            let out = sb.read_file(path, offset, limit)?;
            Ok(json!({"output": out}))
        }
        "sandbox.write_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let out = sb.write_file(path, content)?;
            Ok(json!({"output": out}))
        }
        "sandbox.edit_file" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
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
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let recursive = args
                .get("recursive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({"output": sb.delete(path, recursive)?}))
        }
        "sandbox.ls" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            Ok(json!({"output": sb.ls(path)?}))
        }
        "sandbox.glob" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("*");
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            Ok(json!({"output": sb.glob(pattern, path)?}))
        }
        "sandbox.grep" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let cs = args
                .get("case_sensitive")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Ok(json!({"output": sb.grep(query, path, cs)?}))
        }
        "sandbox.process.execute" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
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
            let kernel = args
                .get("kernel_isolation")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Network access is opt-in for kernel-isolated commands.
            let network = kernel.then(|| kernel_network_enabled(args));
            let result = run_process(&sb, command, timeout, limits, network)?;
            serde_json::to_value(result).map_err(|error| error.to_string())
        }
        "sandbox.execute" => {
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let sb = reg.sandboxes.get(h).ok_or("Invalid sandbox handle")?;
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
                return Err("timeout must be a positive finite number".to_string());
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

/// Run one shell command; `network` is `Some` for a kernel-isolated command. A cancelable call
/// (ish_ffi_call_with_completion_handlers) runs the process as a task that a cancelled token
/// aborts, which kills the child's process group.
fn run_process(
    sb: &LocalSandbox,
    command: &str,
    timeout: Duration,
    limits: ProcessLimits,
    network: Option<bool>,
) -> Result<crate::sandbox::ProcessExecution, String> {
    if super::call_cancellation().is_some() {
        let (command, backend) = match network {
            Some(network) => {
                let (wrapped, backend) = sb.kernel_isolated_command(command, network)?;
                (wrapped, Some(backend.to_string()))
            }
            None => (command.to_string(), None),
        };
        let sandbox = sb.clone();
        let mut result = super::run_on_shared_ffi_runtime_no_enter(async move {
            sandbox
                .execute_process_async(command, timeout, limits)
                .await
        })??;
        result.isolation_backend = backend;
        Ok(result)
    } else if let Some(network) = network {
        sb.execute_kernel_process(command, timeout, limits, network)
    } else {
        sb.execute_process(command, timeout, limits)
    }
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
                .ok_or("default_timeout must be a positive finite number")?,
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
        Some(_) => Err(format!("{field} must be a boolean")),
    }
}

fn kernel_network_enabled(args: &Value) -> bool {
    args.get("network")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_network_access_requires_an_explicit_true_value() {
        assert!(!kernel_network_enabled(&json!({})));
        assert!(!kernel_network_enabled(&json!({"network": false})));
        assert!(kernel_network_enabled(&json!({"network": true})));
    }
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
        assert_eq!(error, "timeout_seconds must be finite and non-negative");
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
        assert_eq!(tools[3]["base_payload"]["recursive"], true);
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
        assert_eq!(
            names,
            [
                "read_file",
                "write_file",
                "edit_file",
                "delete",
                "ls",
                "glob",
                "grep",
                "execute"
            ]
        );
        assert!(tools.iter().all(|tool| {
            tool["operation"].is_string()
                && tool["description"].is_string()
                && tool["parameters"].is_object()
        }));
        assert_eq!(tools[3]["base_payload"]["recursive"], true);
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
    }
}

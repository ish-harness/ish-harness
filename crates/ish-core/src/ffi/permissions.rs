use super::{handles::UniversalHandleRegistry, next_handle};
use crate::data_plane::permissions::file_tool_operation;
use crate::permissions::{
    check_network_domain, sanitize_data_plane, NativeDataPlanePolicy, PermissionRule,
    PermissionsManager, RegisterAccessRule, SecretMasker,
};
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Options for `security.masker.unmask_nested`: the host-independent parameters
/// of the Python `NativeSecretMasker.unmask_nested` adapter.
struct UnmaskOptions<'a> {
    principal: &'a str,
    target_tool: &'a str,
    policy: Option<&'a NativeDataPlanePolicy>,
    fail_closed: bool,
    skip_plain_policy_sanitization: bool,
    /// Present when the caller supplied a tool backend: `(secret_input_paths, schema)`.
    tool_backend: Option<(Vec<String>, Option<Value>)>,
    /// Paths (arrays of object keys / array indexes) whose values are returned unchanged.
    opaque_paths: Vec<Vec<Value>>,
}

/// Parses `opaque_paths`: an array of paths, each an array of string keys / integer indexes.
fn parse_opaque_paths(args: &Value) -> Result<Vec<Vec<Value>>, String> {
    match args.get("opaque_paths") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(paths)) => paths
            .iter()
            .map(|path| match path {
                Value::Array(segments)
                    if segments
                        .iter()
                        .all(|s| s.is_string() || s.is_u64() || s.is_i64()) =>
                {
                    Ok(segments.clone())
                }
                _ => Err(
                    "opaque_paths must be an array of paths (arrays of strings/integers)".into(),
                ),
            })
            .collect(),
        Some(_) => {
            Err("opaque_paths must be an array of paths (arrays of strings/integers)".into())
        }
    }
}

/// Nested JSON walk shared by `data_policy.sanitize_nested` and `security.find_forged_secret`.
fn sanitize_nested_json(
    value: &Value,
    policy: &NativeDataPlanePolicy,
    opaque: &[Vec<Value>],
    segments: &mut Vec<Value>,
) -> Value {
    if opaque.iter().any(|path| path == segments) {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(policy.sanitize(text)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(index, child)| {
                    segments.push(json!(index));
                    let out = sanitize_nested_json(child, policy, opaque, segments);
                    segments.pop();
                    out
                })
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, child)| {
                    segments.push(json!(key));
                    let out = sanitize_nested_json(child, policy, opaque, segments);
                    segments.pop();
                    (key.clone(), out)
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn find_forged_secret_path(
    value: &Value,
    opaque: &[Vec<Value>],
    segments: &mut Vec<Value>,
    display: String,
) -> Option<String> {
    if opaque.iter().any(|path| path == segments) {
        return None;
    }
    match value {
        Value::String(text) => text.contains("[SECRET:").then_some(display),
        Value::Array(items) => items.iter().enumerate().find_map(|(index, child)| {
            segments.push(json!(index));
            let found =
                find_forged_secret_path(child, opaque, segments, format!("{display}[{index}]"));
            segments.pop();
            found
        }),
        Value::Object(map) => map.iter().find_map(|(key, child)| {
            segments.push(json!(key));
            let child_display = if display.is_empty() {
                key.clone()
            } else {
                format!("{display}.{key}")
            };
            let found = find_forged_secret_path(child, opaque, segments, child_display);
            segments.pop();
            found
        }),
        _ => None,
    }
}

/// `security.masker.unmask_nested`; `ignore_policy` drops `policy_handle` (a host sanitizes instead).
/// A refusal of the secret-unmasking policy (`SecurityPolicyError: ...`) carries the stable code
/// `security_policy_violation`; other errors keep their text.
fn security_policy_code(error: String) -> String {
    if error.starts_with("SecurityPolicyError") {
        let details = serde_json::json!({"message": error});
        crate::ffi::coded_error_with_details("security_policy_violation", error, details)
    } else {
        error
    }
}

pub(super) fn unmask_nested_value(
    args: &Value,
    reg: &UniversalHandleRegistry,
    ignore_policy: bool,
) -> Result<Value, String> {
    let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
    let masker = reg
        .maskers
        .get(handle)
        .ok_or("Invalid secret masker handle")?;
    let value = args.get("value").cloned().unwrap_or(Value::Null);
    let principal = args
        .get("principal")
        .and_then(Value::as_str)
        .unwrap_or("agent");
    let target = args
        .get("target_tool")
        .and_then(Value::as_str)
        .unwrap_or("*");
    let path = args
        .get("argument_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fail_closed = args
        .get("fail_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let policy = args
        .get("policy_handle")
        .filter(|_| !ignore_policy)
        .and_then(Value::as_str)
        .and_then(|handle| reg.data_plane_policies.get(handle));
    let string_list = |key: &str| -> Result<Option<Vec<String>>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{key} must be an array of strings"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(_) => Err(format!("{key} must be an array of strings")),
        }
    };
    let secret_input_paths = string_list("secret_input_paths")?;
    let tool_schema = args.get("tool_schema").filter(|v| !v.is_null()).cloned();
    let tool_backend = if secret_input_paths.is_some() || tool_schema.is_some() {
        Some((secret_input_paths.unwrap_or_default(), tool_schema))
    } else {
        None
    };
    let options = UnmaskOptions {
        principal,
        target_tool: target,
        policy: policy.as_deref(),
        fail_closed,
        skip_plain_policy_sanitization: args
            .get("skip_plain_policy_sanitization")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        tool_backend,
        opaque_paths: parse_opaque_paths(args)?,
    };
    unmask_json_value(&value, &masker, path, &mut Vec::new(), &options)
}

/// Paths (as in `opaque_paths`) of the strings of `unmasked` a host sanitizer must process: every
/// string, except, with `skip_plain`, one whose input was a string without a `[SECRET:` token. Objects
/// and arrays are followed only where the input had the same shape.
pub(super) fn host_sanitize_paths(
    original: &Value,
    unmasked: &Value,
    skip_plain: bool,
    segments: &mut Vec<Value>,
    out: &mut Vec<Value>,
) {
    match (unmasked, original) {
        (Value::String(_), Value::String(text)) if skip_plain && !text.contains("[SECRET:") => {}
        (Value::String(_), _) => out.push(Value::Array(segments.clone())),
        (Value::Object(map), Value::Object(input)) => {
            for (key, child) in map {
                segments.push(json!(key));
                host_sanitize_paths(
                    input.get(key).unwrap_or(&Value::Null),
                    child,
                    skip_plain,
                    segments,
                    out,
                );
                segments.pop();
            }
        }
        (Value::Array(items), Value::Array(input)) => {
            for (index, (child, before)) in items.iter().zip(input).enumerate() {
                segments.push(json!(index));
                host_sanitize_paths(before, child, skip_plain, segments, out);
                segments.pop();
            }
        }
        _ => {}
    }
}

fn unmask_json_value(
    value: &Value,
    masker: &SecretMasker,
    argument_path: &str,
    segments: &mut Vec<Value>,
    opts: &UnmaskOptions<'_>,
) -> Result<Value, String> {
    if opts.opaque_paths.iter().any(|p| p == segments) {
        return Ok(value.clone());
    }
    let sanitize = |text: String| -> String {
        match opts.policy.filter(|p| p.mask_secrets || p.mask_pii) {
            Some(policy) => policy.sanitize(&text),
            None => text,
        }
    };
    match value {
        Value::String(text) => {
            if !text.contains("[SECRET:") {
                if opts.skip_plain_policy_sanitization {
                    return Ok(value.clone());
                }
                return Ok(Value::String(sanitize(text.clone())));
            }
            if opts.tool_backend.is_none() && !opts.fail_closed {
                let resolved = masker.unmask_str_with_policy(
                    text,
                    opts.principal,
                    opts.target_tool,
                    opts.policy,
                );
                return Ok(Value::String(sanitize(resolved)));
            }
            static TOKENS: OnceLock<regex::Regex> = OnceLock::new();
            let tokens =
                TOKENS.get_or_init(|| regex::Regex::new(r"\[SECRET:[a-zA-Z0-9_-]+\]").unwrap());
            let mut resolved = text.clone();
            for token in tokens.find_iter(text) {
                let token = token.as_str();
                if !masker.has_token(token) {
                    return Err(format!(
                        "SecurityPolicyError: Forged or unissued secret reference '{token}' rejected by anti-injection gate"
                    ));
                }
                if let Some((paths, schema)) = &opts.tool_backend {
                    if !crate::runner::accepts_secret_at_path(paths, schema.as_ref(), argument_path)
                    {
                        return Err(format!(
                            "SecurityPolicyError: Tool '{}' parameter '{}' is missing 'x-ish-secret-input' annotation",
                            opts.target_tool, argument_path
                        ));
                    }
                }
                let reference = crate::permissions::SecretRef(token.to_string());
                let path = if argument_path.is_empty() {
                    "*"
                } else {
                    argument_path
                };
                match masker.resolve_secret_reference(
                    &reference,
                    &crate::permissions::Principal(opts.principal.to_string()),
                    &crate::permissions::CanonicalToolId(opts.target_tool.to_string()),
                    &crate::permissions::ArgumentPath(path.to_string()),
                    opts.policy,
                ) {
                    Ok(secret) => resolved = resolved.replace(token, &secret.0),
                    Err(crate::permissions::SecurityPolicyError::SanitizationOverride(
                        redacted,
                    )) => resolved = resolved.replace(token, &redacted),
                    Err(error) => {
                        let text = error.to_string();
                        return Err(if text.starts_with("SecurityPolicyError:") {
                            text
                        } else {
                            format!("SecurityPolicyError: {text}")
                        });
                    }
                }
            }
            Ok(Value::String(sanitize(resolved)))
        }
        Value::Array(values) => values
            .iter()
            .enumerate()
            .map(|(index, child)| {
                segments.push(json!(index));
                let out = unmask_json_value(
                    child,
                    masker,
                    &format!("{argument_path}[{index}]"),
                    segments,
                    opts,
                );
                segments.pop();
                out
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .map(|(key, child)| {
                let child_path = if argument_path.is_empty() {
                    key.clone()
                } else {
                    format!("{argument_path}.{key}")
                };
                segments.push(json!(key));
                let out = unmask_json_value(child, masker, &child_path, segments, opts);
                segments.pop();
                out.map(|resolved| (key.clone(), resolved))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(Value::Object),
        _ => Ok(value.clone()),
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "permissions.create"
            | "permissions.check"
            | "permissions.check_file_tool"
            | "permissions.explain_file_tool"
            | "permissions.check_tool_call"
            | "permissions.remove"
            | "permissions.describe"
            | "data_policy.create"
            | "data_policy.describe"
            | "data_policy.check"
            | "data_policy.payload_length"
            | "data_policy.sanitize"
            | "data_policy.sanitize_nested"
            | "security.find_forged_secret"
            | "data_policy.normalize_callback_result"
            | "security.masker.create"
            | "security.masker.register"
            | "security.masker.mask"
            | "security.masker.unmask"
            | "security.masker.revoke"
            | "security.masker.info"
            | "security.masker.has"
            | "security.masker.valid"
            | "security.masker.register_capability"
            | "security.masker.resolve"
            | "security.masker.unmask_nested"
            | "security.masker.unmask_nested_host"
            | "security.sanitize"
            | "security.check_domain"
    ) {
        return None;
    }

    Some((|| match op {
        "permissions.create" => {
            let default_mode = args
                .get("default_mode")
                .and_then(|v| v.as_str())
                .filter(|mode| !mode.trim().is_empty())
                .unwrap_or("allow");
            let mut rules = Vec::new();
            if let Some(arr) = args.get("rules").and_then(|v| v.as_array()) {
                for r in arr {
                    let paths: Vec<String> = r
                        .get("paths")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect::<Vec<String>>()
                        })
                        .unwrap_or_default();
                    let operations: Vec<String> = r
                        .get("operations")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect::<Vec<String>>()
                        })
                        .filter(|operations| !operations.is_empty())
                        .unwrap_or_else(|| vec!["*".to_string()]);
                    let mode = r
                        .get("mode")
                        .and_then(|v| v.as_str())
                        .filter(|mode| !mode.trim().is_empty())
                        .unwrap_or("allow")
                        .to_string();
                    rules.push(PermissionRule {
                        paths,
                        operations,
                        mode,
                    });
                }
            }
            let id = next_handle("perm");
            reg.permissions
                .insert(id.clone(), PermissionsManager::new(rules, default_mode));
            Ok(json!({"handle": id}))
        }
        "permissions.check" => {
            let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
            let pm = reg.permissions.get(h).ok_or("Invalid permissions handle")?;
            let op_name = args
                .get("operation")
                .and_then(|v| v.as_str())
                .unwrap_or("read");
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let decision = pm.explain(op_name, path);
            Ok(serde_json::to_value(decision).unwrap_or_else(|_| json!({"allowed": false})))
        }
        "permissions.check_file_tool" => {
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let pm = reg.permissions.get(h).ok_or("Invalid permissions handle")?;
            let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"allowed": pm.check_file_tool(tool_name, path)}))
        }
        "permissions.explain_file_tool" => {
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let pm = reg.permissions.get(h).ok_or("Invalid permissions handle")?;
            let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            match file_tool_operation(tool_name) {
                Some(_) => Ok(json!({"decision": pm.explain_file_tool(tool_name, path)})),
                None => Ok(json!({"decision": null})),
            }
        }
        "permissions.check_tool_call" => {
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let pm = reg.permissions.get(h).ok_or("Invalid permissions handle")?;
            let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
            let payload = args
                .get("input_payload")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let target = ["path", "file_path", "command"]
                .iter()
                .filter_map(|key| payload.get(*key).and_then(Value::as_str))
                .find(|value| !value.is_empty())
                .unwrap_or("");
            let decision =
                file_tool_operation(tool_name).map(|_| pm.explain_file_tool(tool_name, target));
            let (allowed, reason) = match decision {
                Some(Some(decision)) => (decision.allowed, decision.reason),
                _ => (true, String::new()),
            };
            let message = if allowed {
                String::new()
            } else {
                format!(
                    "Access denied for tool '{tool_name}' at '{target}': {}.",
                    if reason.is_empty() {
                        "denied by permissions policy"
                    } else {
                        &reason
                    }
                )
            };
            Ok(json!({"allowed":allowed,"reason":reason,"target":target,"message":message}))
        }
        "permissions.describe" => {
            // The manager as JSON, defaults applied: permissions.create accepts it unchanged.
            let h = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let pm = reg.permissions.get(h).ok_or("Invalid permissions handle")?;
            let rules = pm
                .rules
                .iter()
                .map(|rule| json!({"paths": rule.paths, "operations": rule.operations, "mode": rule.mode}))
                .collect::<Vec<_>>();
            Ok(json!({"rules": rules, "default_mode": pm.default_mode}))
        }
        "permissions.remove" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"removed": reg.permissions.remove(handle).is_some()}))
        }
        "data_policy.create" => {
            let default_mode = args
                .get("default_mode")
                .and_then(Value::as_str)
                .filter(|mode| !mode.trim().is_empty())
                .unwrap_or("allow");
            let rules = args
                .get("rules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|rule| RegisterAccessRule {
                    agent_pattern: rule
                        .get("agent_pattern")
                        .and_then(Value::as_str)
                        .unwrap_or("*")
                        .to_string(),
                    source_tool_pattern: rule
                        .get("source_tool_pattern")
                        .and_then(Value::as_str)
                        .unwrap_or("*")
                        .to_string(),
                    target_tool_pattern: rule
                        .get("target_tool_pattern")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    mode: rule
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("allow")
                        .to_string(),
                })
                .collect::<Vec<_>>();
            let mask_secrets = args
                .get("mask_secrets")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mask_pii = args
                .get("mask_pii")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let custom_patterns = args
                .get("custom_patterns")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    Some((
                        p.get(0)?.as_str()?.to_string(),
                        p.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect();
            let policy = NativeDataPlanePolicy::with_sanitization(
                rules,
                default_mode,
                mask_secrets,
                mask_pii,
                custom_patterns,
            );
            let id = next_handle("policy");
            reg.data_plane_policies.insert(id.clone(), policy);
            Ok(json!({"handle": id}))
        }
        "data_policy.describe" => {
            // The policy as JSON, defaults applied (an unset target pattern is "*"):
            // data_policy.create accepts it unchanged.
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let policy = reg
                .data_plane_policies
                .get(handle)
                .ok_or("Invalid data policy handle")?;
            let rules = policy
                .rules
                .iter()
                .map(|rule| {
                    json!({
                        "agent_pattern": rule.agent_pattern,
                        "source_tool_pattern": rule.source_tool_pattern,
                        "target_tool_pattern": rule.target_tool_pattern.as_deref().unwrap_or("*"),
                        "mode": rule.mode,
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "rules": rules,
                "default_mode": policy.default_mode,
                "mask_secrets": policy.mask_secrets,
                "mask_pii": policy.mask_pii,
                "custom_patterns": policy.custom_patterns,
            }))
        }
        "data_policy.check" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let policy = reg
                .data_plane_policies
                .get(handle)
                .ok_or("Invalid data policy handle")?;
            let agent = args
                .get("agent_name")
                .and_then(Value::as_str)
                .unwrap_or("agent");
            let source = args
                .get("source_tool")
                .and_then(Value::as_str)
                .unwrap_or("");
            let target = args
                .get("target_tool")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({"allowed": policy.check_access_with_target(agent, target, source)}))
        }
        "data_policy.payload_length" => {
            let payload = match args.get("payload") {
                None | Some(Value::Null) => "",
                Some(Value::String(payload)) => payload,
                Some(_) => return Err("payload must be a string or null".into()),
            };
            Ok(json!({"payload_length": payload.len()}))
        }
        "data_policy.sanitize" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let policy = reg
                .data_plane_policies
                .get(handle)
                .ok_or("Invalid data policy handle")?;
            let payload = match args.get("payload") {
                None | Some(Value::Null) => "",
                Some(Value::String(payload)) => payload,
                Some(_) => return Err("payload must be a string or null".into()),
            };
            Ok(json!({"sanitized": policy.sanitize(payload)}))
        }
        "data_policy.sanitize_nested" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let policy = reg
                .data_plane_policies
                .get(handle)
                .ok_or("Invalid data policy handle")?;
            let value = args.get("value").cloned().unwrap_or(Value::Null);
            let opaque = parse_opaque_paths(args)?;
            Ok(
                json!({"sanitized": sanitize_nested_json(&value, &policy, &opaque, &mut Vec::new())}),
            )
        }
        "security.find_forged_secret" => {
            let value = args.get("value").unwrap_or(&Value::Null);
            let opaque = parse_opaque_paths(args)?;
            Ok(
                json!({"path": find_forged_secret_path(value, &opaque, &mut Vec::new(), String::new())}),
            )
        }
        "data_policy.normalize_callback_result" => {
            let action = match args.get("action").and_then(Value::as_str) {
                Some("authorize") => crate::data_plane::PolicyCallbackAction::Authorize,
                Some("sanitize") => crate::data_plane::PolicyCallbackAction::Sanitize,
                _ => return Err("Policy callback action must be 'authorize' or 'sanitize'".into()),
            };
            let result = args
                .get("result")
                .ok_or("Policy callback result is required")?;
            let decision = crate::data_plane::normalize_policy_callback_result(action, result)?;
            Ok(serde_json::to_value(decision).unwrap_or_else(|_| json!({"allowed": false})))
        }
        "security.masker.create" => {
            let secrets = args
                .get("known_secrets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let id = next_handle("masker");
            let session_id = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
            let tenant_id = args
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or("default_tenant");
            let ttl = args
                .get("default_ttl_secs")
                .and_then(Value::as_f64)
                .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
                .unwrap_or(3600.0);
            reg.maskers.insert(
                id.clone(),
                SecretMasker::with_session(secrets, &session_id, tenant_id, ttl),
            );
            Ok(json!({"handle": id}))
        }
        "security.masker.info" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            Ok(
                json!({"session_id": masker.session_id, "tenant_id": masker.tenant_id, "default_ttl_secs": masker.default_ttl_secs}),
            )
        }
        "security.masker.has" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let token = args.get("token").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"has_token": masker.has_token(token)}))
        }
        "security.masker.valid" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let token = args.get("token").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"valid": masker.is_valid_token(token)}))
        }
        "security.masker.register" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let secret = args.get("secret").and_then(Value::as_str).unwrap_or("");
            let provenance = args
                .get("provenance")
                .and_then(Value::as_str)
                .unwrap_or("system");
            Ok(json!({"reference": masker.register_with_provenance(secret, provenance)}))
        }
        "security.masker.register_capability" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let strings = |key: &str| {
                args.get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let secret = args.get("secret").and_then(Value::as_str).unwrap_or("");
            let provenance = args
                .get("provenance")
                .and_then(Value::as_str)
                .unwrap_or("system");
            let principal = args
                .get("calling_principal")
                .and_then(Value::as_str)
                .unwrap_or("*");
            let targets = strings("allowed_targets");
            let paths = strings("allowed_argument_paths");
            let ttl = args.get("ttl_secs").and_then(Value::as_f64);
            let reference =
                masker.register_capability(secret, provenance, principal, targets, paths, ttl);
            Ok(json!({"reference": reference}))
        }
        "security.masker.mask" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let provenance = args
                .get("provenance")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Ok(json!({"text": masker.mask_with_provenance(text, provenance)}))
        }
        "security.masker.unmask" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let principal = args
                .get("principal")
                .and_then(Value::as_str)
                .unwrap_or("agent");
            let target = args
                .get("target_tool")
                .and_then(Value::as_str)
                .unwrap_or("*");
            let policy = args
                .get("policy_handle")
                .and_then(Value::as_str)
                .and_then(|handle| reg.data_plane_policies.get(handle));
            Ok(
                json!({"text": masker.unmask_str_with_policy(text, principal, target, policy.as_deref())}),
            )
        }
        "security.masker.resolve" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let token = args.get("token").and_then(Value::as_str).unwrap_or("");
            let principal = args
                .get("principal")
                .and_then(Value::as_str)
                .unwrap_or("agent");
            let target = args
                .get("target_tool")
                .and_then(Value::as_str)
                .unwrap_or("*");
            let path = args
                .get("argument_path")
                .and_then(Value::as_str)
                .unwrap_or("*");
            let policy = args
                .get("policy_handle")
                .and_then(Value::as_str)
                .and_then(|handle| reg.data_plane_policies.get(handle));
            match masker.resolve_secret_reference(
                &crate::permissions::SecretRef(token.to_string()),
                &crate::permissions::Principal(principal.to_string()),
                &crate::permissions::CanonicalToolId(target.to_string()),
                &crate::permissions::ArgumentPath(path.to_string()),
                policy.as_deref(),
            ) {
                Ok(secret) => Ok(json!({"secret": secret.0})),
                Err(crate::permissions::SecurityPolicyError::SanitizationOverride(redacted)) => {
                    Ok(json!({"secret": redacted}))
                }
                // Every refusal is a secret-policy violation with the stable code.
                Err(error) => Err(security_policy_code(error.to_string())),
            }
        }
        "security.masker.unmask_nested" => {
            unmask_nested_value(args, reg, false).map_err(security_policy_code)
        }
        "security.masker.unmask_nested_host" => {
            // A host policy with its own sanitizer: Rust applies no policy and names the strings
            // the host sanitizer must process.
            let host_sanitize = args
                .get("host_sanitize")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let value =
                unmask_nested_value(args, reg, host_sanitize).map_err(security_policy_code)?;
            let mut paths = Vec::new();
            if host_sanitize {
                host_sanitize_paths(
                    args.get("value").unwrap_or(&Value::Null),
                    &value,
                    args.get("skip_plain_policy_sanitization")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    &mut Vec::new(),
                    &mut paths,
                );
            }
            Ok(json!({"value": value, "host_sanitize_paths": paths}))
        }
        "security.masker.revoke" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let masker = reg
                .maskers
                .get(handle)
                .ok_or("Invalid secret masker handle")?;
            let token = args.get("token").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"revoked": masker.revoke_token(token)}))
        }
        "security.sanitize" => {
            let payload = args.get("payload").and_then(|v| v.as_str()).unwrap_or("");
            let mask_secrets = args
                .get("mask_secrets")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let mask_pii = args
                .get("mask_pii")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Ok(json!({"sanitized": sanitize_data_plane(payload, mask_secrets, mask_pii, &[])}))
        }
        "security.check_domain" => {
            let url = args.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let allowed: Vec<String> = args
                .get("allowed_domains")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let def_allow = args
                .get("default_allow")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(json!({"allowed": check_network_domain(url, &allowed, def_allow)}))
        }
        _ => unreachable!("operation set checked above"),
    })())
}

#[cfg(test)]
mod tests {
    use super::dispatch;
    use crate::ffi::handles::UniversalHandleRegistry;
    use serde_json::json;

    #[test]
    fn permission_and_data_policy_operations_keep_handle_lifecycle() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "permissions.create",
            &json!({
                "default_mode": "deny",
                "rules": [{"paths": ["/tmp/*"], "operations": ["read"], "mode": "allow"}]
            }),
            &registry,
        )
        .expect("permissions operation")
        .expect("create permission manager");
        let handle = created["handle"].as_str().expect("created handle");
        let allowed = dispatch(
            "permissions.check",
            &json!({"handle": handle, "operation": "read", "path": "/tmp/item"}),
            &registry,
        )
        .expect("permissions operation")
        .expect("check permission");
        assert_eq!(allowed["allowed"], true);
        let removed = dispatch("permissions.remove", &json!({"handle": handle}), &registry)
            .expect("permissions operation")
            .expect("remove permission manager");
        assert_eq!(removed["removed"], true);

        let policy = dispatch(
            "data_policy.create",
            &json!({"default_mode": "deny", "rules": [], "mask_secrets": true}),
            &registry,
        )
        .expect("data policy operation")
        .expect("create policy");
        let handle = policy["handle"].as_str().expect("created handle");
        let sanitized = dispatch(
            "data_policy.sanitize",
            &json!({"handle": handle, "payload": "api_key=abcdefghijklmnop1234"}),
            &registry,
        )
        .expect("data policy operation")
        .expect("sanitize payload");
        assert_ne!(sanitized["sanitized"], "api_key=abcdefghijklmnop1234");
    }

    #[test]
    fn nested_sanitize_and_forged_secret_scan_honor_opaque_paths() {
        let registry = UniversalHandleRegistry::default();
        let policy = dispatch(
            "data_policy.create",
            &json!({"default_mode": "allow", "mask_pii": true}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let handle = policy["handle"].as_str().unwrap();
        let sanitized = dispatch(
            "data_policy.sanitize_nested",
            &json!({
                "handle": handle,
                "value": {"contact": {"email": "alice@example.com"}, "host_path": "bob@example.com",
                          "items": ["call 212-555-0199"], "n": 3},
                "opaque_paths": [["host_path"]],
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            sanitized["sanitized"]["contact"]["email"],
            "[REDACTED_EMAIL]"
        );
        assert_eq!(sanitized["sanitized"]["host_path"], "bob@example.com");
        assert_eq!(sanitized["sanitized"]["items"][0], "call [REDACTED_PHONE]");
        assert_eq!(sanitized["sanitized"]["n"], 3);
        assert!(dispatch(
            "data_policy.sanitize_nested",
            &json!({"handle": "missing", "value": 1}),
            &registry
        )
        .unwrap()
        .is_err());

        let found = |value: serde_json::Value, opaque: serde_json::Value| {
            dispatch(
                "security.find_forged_secret",
                &json!({"value": value, "opaque_paths": opaque}),
                &registry,
            )
            .unwrap()
            .unwrap()["path"]
                .clone()
        };
        assert_eq!(
            found(
                json!({"ordinary": ["ok", {"token": "[SECRET:forged]"}]}),
                json!([])
            ),
            "ordinary[1].token"
        );
        assert_eq!(
            found(json!({"a": ["plain", {"t": "safe"}]}), json!([])),
            serde_json::Value::Null
        );
        assert_eq!(
            found(
                json!({"opaque_path": {"value": "[SECRET:x]"}, "list": ["[SECRET:y]"]}),
                json!([["opaque_path"], ["list", 0]])
            ),
            serde_json::Value::Null
        );
    }

    #[test]
    fn data_policy_defaults_to_allow_and_honors_explicit_modes() {
        let registry = UniversalHandleRegistry::default();
        for (default_mode, expected) in [(None, true), (Some("allow"), true), (Some("deny"), false)]
        {
            let mut args = serde_json::Map::new();
            args.insert("rules".to_string(), json!([]));
            if let Some(mode) = default_mode {
                args.insert("default_mode".to_string(), json!(mode));
            }
            let created = dispatch("data_policy.create", &json!(args), &registry)
                .expect("data policy operation")
                .expect("create policy");
            let decision = dispatch(
                "data_policy.check",
                &json!({"handle": created["handle"], "agent_name": "agent", "source_tool": "source", "target_tool": "target"}),
                &registry,
            ).expect("data policy operation").expect("check policy");
            assert_eq!(decision["allowed"], expected);
        }
    }

    #[test]
    fn permission_defaults_are_applied_only_by_rust() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "permissions.create",
            &json!({
                "default_mode":"",
                "rules":[{"paths":["secret/**"],"operations":[],"mode":""}]
            }),
            &registry,
        )
        .expect("permissions operation")
        .expect("create permissions");
        let handle = created["handle"].as_str().expect("handle");
        let decision = dispatch(
            "permissions.check",
            &json!({"handle":handle,"operation":"read","path":"secret/key.txt"}),
            &registry,
        )
        .expect("permissions operation")
        .expect("evaluate default rule");
        assert_eq!(decision["allowed"], true);
        assert_eq!(decision["source"], "rule");
        assert_eq!(decision["matched_pattern"], "secret/**");
    }

    #[test]
    fn security_operations_and_unknown_fallback_are_preserved() {
        let registry = UniversalHandleRegistry::default();
        assert!(dispatch("unrelated.operation", &json!({}), &registry).is_none());
        let created = dispatch(
            "security.masker.create",
            &json!({"known_secrets": ["secret-value"]}),
            &registry,
        )
        .expect("masker operation")
        .expect("create masker");
        let handle = created["handle"].as_str().expect("created handle");
        let masked = dispatch(
            "security.masker.mask",
            &json!({"handle": handle, "text": "use secret-value now"}),
            &registry,
        )
        .expect("masker operation")
        .expect("mask text");
        assert!(!masked["text"].as_str().unwrap().contains("secret-value"));
    }

    #[test]
    fn secret_masker_default_ttl_and_invalid_values_are_normalized_in_rust() {
        let registry = UniversalHandleRegistry::default();
        for (ttl, expected) in [
            (None, 3600.0),
            (Some(-1.0), 3600.0),
            (Some(0.0), 3600.0),
            (Some(30.0), 30.0),
        ] {
            let mut args = serde_json::Map::new();
            args.insert("known_secrets".into(), json!([]));
            if let Some(ttl) = ttl {
                args.insert("default_ttl_secs".into(), json!(ttl));
            }
            let created = dispatch("security.masker.create", &json!(args), &registry)
                .expect("masker operation")
                .expect("create masker");
            let info = dispatch(
                "security.masker.info",
                &json!({"handle": created["handle"]}),
                &registry,
            )
            .expect("masker operation")
            .expect("masker info");
            assert_eq!(info["default_ttl_secs"], expected);
        }
    }

    #[test]
    fn secret_capability_resolution_checks_principal_target_and_nested_path() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch(
            "security.masker.create",
            &json!({"known_secrets": [], "session_id": "session-a", "tenant_id": "tenant-a", "default_ttl_secs": 60}),
            &registry,
        ).unwrap().unwrap();
        let handle = created["handle"].as_str().unwrap();
        let info = dispatch(
            "security.masker.info",
            &json!({"handle": handle}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(info["session_id"], "session-a");
        assert_eq!(info["tenant_id"], "tenant-a");
        assert_eq!(info["default_ttl_secs"], 60.0);

        let registered = dispatch(
            "security.masker.register_capability",
            &json!({
                "handle": handle, "secret": "capability-secret-1", "provenance": "vault",
                "calling_principal": "worker-*", "allowed_targets": ["payments.*"],
                "allowed_argument_paths": ["payload.credentials.*"], "ttl_secs": 30
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        let token = registered["reference"].as_str().unwrap();
        assert_eq!(
            dispatch(
                "security.masker.has",
                &json!({"handle":handle,"token":token}),
                &registry
            )
            .unwrap()
            .unwrap()["has_token"],
            true
        );
        assert_eq!(
            dispatch(
                "security.masker.valid",
                &json!({"handle":handle,"token":token}),
                &registry
            )
            .unwrap()
            .unwrap()["valid"],
            true
        );

        let resolved = dispatch("security.masker.resolve", &json!({
            "handle": handle, "token": token, "principal": "worker-7", "target_tool": "payments.charge",
            "argument_path": "payload.credentials.api_key"
        }), &registry).unwrap().unwrap();
        assert_eq!(resolved["secret"], "capability-secret-1");
        let nested = dispatch("security.masker.unmask_nested", &json!({
            "handle": handle, "principal": "worker-7", "target_tool": "payments.charge", "fail_closed": true,
            "value": {"payload": {"credentials": {"api_key": token}}}
        }), &registry).unwrap().unwrap();
        assert_eq!(
            nested["payload"]["credentials"]["api_key"],
            "capability-secret-1"
        );

        // Host-independent options of unmask_nested (tool backend, opaque paths, plain skip).
        let plain = dispatch(
            "security.masker.unmask_nested",
            &json!({
                "handle": handle, "principal": "worker-7", "target_tool": "payments.charge",
                "skip_plain_policy_sanitization": true,
                "value": {"keep": [token], "plain": "ok", "opaque": "[SECRET:forged]"},
                "opaque_paths": [["opaque"]],
                "argument_path": ""
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(plain["opaque"], "[SECRET:forged]");
        assert_eq!(plain["plain"], "ok");
        let plain_masker = dispatch(
            "security.masker.create",
            &json!({"known_secrets": [], "session_id": "s", "tenant_id": "t"}),
            &registry,
        )
        .unwrap()
        .unwrap();
        let plain_handle = plain_masker["handle"].as_str().unwrap();
        let plain_token = dispatch(
            "security.masker.register",
            &json!({"handle": plain_handle, "secret": "plain-secret", "provenance": "test"}),
            &registry,
        )
        .unwrap()
        .unwrap()["reference"]
            .as_str()
            .unwrap()
            .to_string();
        let backend_denied = dispatch("security.masker.unmask_nested", &json!({
            "handle": plain_handle, "target_tool": "t.run",
            "value": {"note": plain_token}, "secret_input_paths": [], "tool_schema": {"type": "object"}
        }), &registry).unwrap();
        let denied_text = backend_denied.unwrap_err();
        assert!(denied_text.contains("x-ish-secret-input"), "{denied_text}");
        let backend_ok = dispatch(
            "security.masker.unmask_nested",
            &json!({
                "handle": plain_handle, "target_tool": "t.run",
                "value": {"note": plain_token}, "secret_input_paths": ["note"]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(backend_ok["note"], "plain-secret");
        let backend_allowed = dispatch(
            "security.masker.unmask_nested",
            &json!({
                "handle": handle, "principal": "worker-7", "target_tool": "payments.charge",
                "value": {"payload": {"credentials": {"api_key": token}}},
                "secret_input_paths": ["payload.credentials.api_key"]
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            backend_allowed["payload"]["credentials"]["api_key"],
            "capability-secret-1"
        );
        let forged = dispatch(
            "security.masker.unmask_nested",
            &json!({
                "handle": handle, "fail_closed": true, "value": ["[SECRET:forged-token]"]
            }),
            &registry,
        )
        .unwrap();
        let forged = crate::ffi::agent_run_error_envelope(forged.unwrap_err());
        assert_eq!(forged["code"], "security_policy_violation");
        assert!(forged["error"]
            .as_str()
            .unwrap()
            .starts_with("SecurityPolicyError: Forged or unissued secret reference"));
        assert_eq!(forged["details"]["message"], forged["error"]);

        let denied = dispatch("security.masker.resolve", &json!({
            "handle": handle, "token": token, "principal": "untrusted", "target_tool": "payments.charge",
            "argument_path": "payload.credentials.api_key"
        }), &registry).unwrap();
        assert!(denied.is_err());
        assert_eq!(
            dispatch(
                "security.masker.revoke",
                &json!({"handle":handle,"token":token}),
                &registry
            )
            .unwrap()
            .unwrap()["revoked"],
            true
        );
        assert_eq!(
            dispatch(
                "security.masker.valid",
                &json!({"handle":handle,"token":token}),
                &registry
            )
            .unwrap()
            .unwrap()["valid"],
            false
        );
    }

    #[test]
    fn callback_decision_normalization_is_shared_through_the_abi_dispatcher() {
        let registry = UniversalHandleRegistry::default();
        let sanitized = dispatch(
            "data_policy.normalize_callback_result",
            &json!({
                "action": "sanitize",
                "result": {"allowed": true, "sanitized_payload": "[REDACTED]"}
            }),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(sanitized["allowed"], true);
        assert_eq!(sanitized["sanitized_payload"], "[REDACTED]");

        let denied = dispatch(
            "data_policy.normalize_callback_result",
            &json!({"action": "sanitize", "result": false}),
            &registry,
        )
        .unwrap()
        .unwrap();
        assert_eq!(denied["allowed"], false);
        assert_eq!(denied["reason"], "Custom policy denied sanitization");

        assert!(dispatch(
            "data_policy.normalize_callback_result",
            &json!({"action": "authorize", "result": "deny"}),
            &registry,
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn payload_length_uses_utf8_bytes_in_the_rust_abi() {
        let registry = UniversalHandleRegistry::default();
        assert_eq!(
            dispatch(
                "data_policy.payload_length",
                &json!({"payload": "é🙂"}),
                &registry,
            )
            .unwrap()
            .unwrap()["payload_length"],
            6
        );
        assert_eq!(
            dispatch("data_policy.payload_length", &json!({}), &registry)
                .unwrap()
                .unwrap()["payload_length"],
            0
        );
        assert!(dispatch(
            "data_policy.payload_length",
            &json!({"payload": 1}),
            &registry,
        )
        .unwrap()
        .is_err());
    }
}

#[cfg(test)]
mod unmask_nested_host_tests {
    use super::host_sanitize_paths;
    use serde_json::json;

    #[test]
    fn host_sanitize_paths_follow_the_input_shape() {
        let original = json!({"a": "plain", "b": "[SECRET:x]", "c": [1, "y"], "d": {"e": "z"}});
        let unmasked = json!({"a": "plain", "b": "secret", "c": [1, "y"], "d": {"e": "z"}});
        let mut paths = Vec::new();
        host_sanitize_paths(&original, &unmasked, true, &mut Vec::new(), &mut paths);
        assert_eq!(paths, vec![json!(["b"])]);
        let mut all = Vec::new();
        host_sanitize_paths(&original, &unmasked, false, &mut Vec::new(), &mut all);
        assert_eq!(
            all,
            vec![
                json!(["a"]),
                json!(["b"]),
                json!(["c", 1]),
                json!(["d", "e"])
            ]
        );
        let mut root = Vec::new();
        host_sanitize_paths(&json!("s"), &json!("s"), false, &mut Vec::new(), &mut root);
        assert_eq!(root, vec![json!([])]);
    }
}

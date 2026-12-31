pub use ish_data_plane::{tool_backend, BlobTable, ObjectTable};

use futures::future::BoxFuture;
use std::collections::HashMap;

use super::HostHandleAccessError;
use crate::types::ChatMessage;
use ish_data_plane::callback_failure;

/// A data-plane access check's outcome: `None` when access is allowed, else `Some(failure)`. A
/// failed policy callback fails closed; `failure` is then that callback (the error it reported
/// carries its id), so the denial names it (see [`ish_data_plane::callback_failure`]).
fn denied_by(decision: Result<bool, String>) -> Option<Option<u64>> {
    match decision {
        Ok(true) => None,
        Ok(false) => Some(None),
        Err(error) => Some(callback_failure::first_id(&error)),
    }
}

fn is_data_handle(value: &str) -> bool {
    names_stored_data(value) || contains_secret_reference(value)
}

fn names_stored_data(value: &str) -> bool {
    value == "$SOURCE_DATA"
        || value.starts_with("$SOURCE_DATA:")
        || value.starts_with("$REF:")
        || value.starts_with("$BLOB:")
        || value.starts_with("$DATA:")
}

/// Whether a value of `arguments` is a handle for data the run stored.
pub(crate) fn holds_data_handle(arguments: &serde_json::Value) -> bool {
    match arguments {
        serde_json::Value::String(text) => names_stored_data(text),
        serde_json::Value::Array(items) => items.iter().any(holds_data_handle),
        serde_json::Value::Object(items) => items.values().any(holds_data_handle),
        _ => false,
    }
}

fn contains_secret_reference(value: &str) -> bool {
    for (start, _) in value.match_indices("[SECRET:") {
        let token_start = start + "[SECRET:".len();
        let Some(end) = value[token_start..].find(']') else {
            continue;
        };
        let token = &value[token_start..token_start + end];
        if !token.is_empty()
            && token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return true;
        }
    }
    false
}

/// Apply the host policy sanitizer to ordinary literal string values in a
/// model-supplied tool argument. Handle markers are left for the existing
/// reference resolver, which authorizes and sanitizes their backing payload.
pub(super) fn sanitize_literal_tool_arguments(
    value: &serde_json::Value,
    access_control: &dyn ish_data_plane::permissions::DataPlaneAccessControl,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, String> {
    match value {
        serde_json::Value::String(text) if !text.is_empty() && !is_data_handle(text) => {
            match access_control
                .sanitize_literal_payload(calling_agent, target_tool, text)
                .map_err(|error| format!("DataPlanePolicyError: {error}"))?
            {
                Some(replacement) => Ok(serde_json::Value::String(replacement)),
                None => Ok(value.clone()),
            }
        }
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| {
                sanitize_literal_tool_arguments(item, access_control, calling_agent, target_tool)
            })
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(items) => items
            .iter()
            .map(|(key, item)| {
                sanitize_literal_tool_arguments(item, access_control, calling_agent, target_tool)
                    .map(|sanitized| (key.clone(), sanitized))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(serde_json::Value::Object),
        _ => Ok(value.clone()),
    }
}

/// Sanitize only values that were restored from explicit secret references.
/// Ordinary literal leaves have already passed through the pre-resolution
/// sanitizer, while source/blob handles use their existing resolver policy.
pub(super) fn sanitize_resolved_secret_arguments(
    original: &serde_json::Value,
    resolved: &serde_json::Value,
    access_control: &dyn ish_data_plane::permissions::DataPlaneAccessControl,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, String> {
    match (original, resolved) {
        (serde_json::Value::String(source), serde_json::Value::String(value))
            if contains_secret_reference(source) && !value.is_empty() =>
        {
            match access_control
                .sanitize_literal_payload(calling_agent, target_tool, value)
                .map_err(|error| format!("DataPlanePolicyError: {error}"))?
            {
                Some(replacement) => Ok(serde_json::Value::String(replacement)),
                None => Ok(resolved.clone()),
            }
        }
        (serde_json::Value::Array(sources), serde_json::Value::Array(values)) => values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                sources.get(index).map_or_else(
                    || Ok(value.clone()),
                    |source| {
                        sanitize_resolved_secret_arguments(
                            source,
                            value,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        (serde_json::Value::Object(sources), serde_json::Value::Object(values)) => values
            .iter()
            .map(|(key, value)| {
                sources.get(key).map_or_else(
                    || Ok((key.clone(), value.clone())),
                    |source| {
                        sanitize_resolved_secret_arguments(
                            source,
                            value,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .map(|sanitized| (key.clone(), sanitized))
                    },
                )
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(serde_json::Value::Object),
        _ => Ok(resolved.clone()),
    }
}

pub(super) fn sanitize_resolved_secret_arguments_async<'a>(
    original: &'a serde_json::Value,
    resolved: &'a serde_json::Value,
    access_control: &'a dyn ish_data_plane::permissions::AsyncDataPlaneAccessControl,
    calling_agent: &'a str,
    target_tool: &'a str,
) -> BoxFuture<'a, Result<serde_json::Value, String>> {
    Box::pin(async move {
        match (original, resolved) {
            (serde_json::Value::String(source), serde_json::Value::String(value))
                if contains_secret_reference(source) && !value.is_empty() =>
            {
                match access_control
                    .sanitize_literal_payload(calling_agent, target_tool, value)
                    .await
                    .map_err(|error| format!("DataPlanePolicyError: {error}"))?
                {
                    Some(replacement) => Ok(serde_json::Value::String(replacement)),
                    None => Ok(resolved.clone()),
                }
            }
            (serde_json::Value::Array(sources), serde_json::Value::Array(values)) => {
                let mut sanitized = Vec::with_capacity(values.len());
                for (index, value) in values.iter().enumerate() {
                    let Some(source) = sources.get(index) else {
                        sanitized.push(value.clone());
                        continue;
                    };
                    sanitized.push(
                        sanitize_resolved_secret_arguments_async(
                            source,
                            value,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Array(sanitized))
            }
            (serde_json::Value::Object(sources), serde_json::Value::Object(values)) => {
                let mut sanitized = serde_json::Map::new();
                for (key, value) in values {
                    let Some(source) = sources.get(key) else {
                        sanitized.insert(key.clone(), value.clone());
                        continue;
                    };
                    sanitized.insert(
                        key.clone(),
                        sanitize_resolved_secret_arguments_async(
                            source,
                            value,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Object(sanitized))
            }
            _ => Ok(resolved.clone()),
        }
    })
}

pub(super) fn sanitize_literal_tool_arguments_async<'a>(
    value: &'a serde_json::Value,
    access_control: &'a dyn ish_data_plane::permissions::AsyncDataPlaneAccessControl,
    calling_agent: &'a str,
    target_tool: &'a str,
) -> BoxFuture<'a, Result<serde_json::Value, String>> {
    Box::pin(async move {
        match value {
            serde_json::Value::String(text) if !text.is_empty() && !is_data_handle(text) => {
                match access_control
                    .sanitize_literal_payload(calling_agent, target_tool, text)
                    .await
                    .map_err(|error| format!("DataPlanePolicyError: {error}"))?
                {
                    Some(replacement) => Ok(serde_json::Value::String(replacement)),
                    None => Ok(value.clone()),
                }
            }
            serde_json::Value::Array(items) => {
                let mut sanitized = Vec::with_capacity(items.len());
                for item in items {
                    sanitized.push(
                        sanitize_literal_tool_arguments_async(
                            item,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Array(sanitized))
            }
            serde_json::Value::Object(items) => {
                let mut sanitized = serde_json::Map::new();
                for (key, item) in items {
                    sanitized.insert(
                        key.clone(),
                        sanitize_literal_tool_arguments_async(
                            item,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Object(sanitized))
            }
            _ => Ok(value.clone()),
        }
    })
}

pub fn compact_and_tombstone_messages(
    msgs: Vec<ChatMessage>,
    context_compaction: bool,
    compaction_turn_threshold: usize,
    tombstone_observations: bool,
    tombstone_threshold: usize,
) -> Vec<ChatMessage> {
    compact_and_tombstone_messages_recoverable(
        msgs,
        context_compaction,
        compaction_turn_threshold,
        tombstone_observations,
        tombstone_threshold,
    )
    .0
}

/// Compact runner history while returning the omitted messages for archival.
/// The regular API above remains source-compatible for callers that do not
/// need to retain an archive.
pub fn compact_and_tombstone_messages_recoverable(
    mut msgs: Vec<ChatMessage>,
    context_compaction: bool,
    compaction_turn_threshold: usize,
    tombstone_observations: bool,
    tombstone_threshold: usize,
) -> (Vec<ChatMessage>, Option<crate::context::ContextArchive>) {
    let mut archive = None;
    if context_compaction && msgs.len() > compaction_turn_threshold && msgs.len() > 4 {
        let compacted = crate::context::compact_messages_recoverable(msgs, 0, 2, 2);
        msgs = compacted.messages;
        archive = compacted.archive;
        if let Some(archived) = &archive {
            let key = format!("context_archive_{}", archived.archive_id);
            if let Some(message) = msgs.get_mut(2) {
                message.content = vec![crate::types::MessagePart::text(format!(
                    "### [Dual-Horizon Context Compaction Digest]\n{} messages are archived under `$SOURCE_DATA:{key}`. To restore them, call `ish_read_context_archive` with `archive_id` set to `$SOURCE_DATA:{key}` and request pages with `offset` as needed.",
                    archived.messages.len()
                ))];
            }
        }
    }
    if tombstone_observations {
        let tool_indices: Vec<usize> = msgs
            .iter()
            .enumerate()
            .filter_map(|(i, m)| if m.role == "tool" { Some(i) } else { None })
            .collect();
        if tool_indices.len() > 1 {
            for &i in &tool_indices[..tool_indices.len() - 1] {
                let content_text = msgs[i].text();
                let content_ref = content_text.as_str();
                // Do not tombstone already virtualized handles -- they are already O(1) compact envelopes.
                // Silently replacing them would remove the usable reference structure.
                if content_ref.contains("$DATA:") || content_ref.contains("$BLOB:") {
                    continue;
                }
                let len = content_ref.chars().count();
                if len > tombstone_threshold {
                    let tname = msgs[i].name.as_deref().unwrap_or("tool");
                    msgs[i].content = vec![crate::types::MessagePart::text(format!(
                        "[Output of tool '{}' ({} chars) retained in storage -> $SOURCE_DATA:{}]",
                        tname, len, tname
                    ))];
                }
            }
        }
    }
    (msgs, archive)
}

pub fn virtualize_tool_output(
    output: &str,
    auto_virtualize: bool,
    threshold: usize,
    blob_table: Option<&BlobTable>,
) -> Result<String, String> {
    let char_len = output.chars().count();
    if !auto_virtualize || char_len <= threshold {
        return Ok(output.to_string());
    }
    if let Some(bt) = blob_table {
        match bt.store(output.as_bytes()) {
            Ok(stored_handle) => {
                let handle = stored_handle.replace("$BLOB:", "$DATA:");
                Ok(serde_json::json!({
                    "status": "stored",
                    "handle": handle
                })
                .to_string())
            }
            Err(e) => Err(format!("BlobTable persistence failure: {}", e)),
        }
    } else {
        Err(
            "Cannot virtualize tool output: No BlobTable configured to store backing payload."
                .to_string(),
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dereference_json_value_with_policy(
    val: &serde_json::Value,
    source_data: &HashMap<String, String>,
    inherited_data: &HashMap<String, String>,
    blob_table: Option<&BlobTable>,
    object_table: Option<&ObjectTable>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, String> {
    dereference_json_value_with_access_control(
        val,
        source_data,
        inherited_data,
        blob_table,
        object_table,
        policy,
        None,
        calling_agent,
        target_tool,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dereference_json_value_with_access_control(
    val: &serde_json::Value,
    source_data: &HashMap<String, String>,
    inherited_data: &HashMap<String, String>,
    blob_table: Option<&BlobTable>,
    object_table: Option<&ObjectTable>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    access_control: Option<&dyn crate::permissions::DataPlaneAccessControl>,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, String> {
    let sanitize_resolved = |source: &str, payload: &str| -> Result<String, String> {
        if let Some(control) = access_control {
            if let Some(sanitized) = control
                .sanitize_payload(calling_agent, source, target_tool, payload)
                .map_err(|error| format!("DataPlanePolicyError: {error}"))?
            {
                return Ok(sanitized);
            }
        }
        Ok(policy
            .map(|policy| policy.sanitize(payload))
            .unwrap_or_else(|| payload.to_string()))
    };
    // `Some(failure)` when access to `source` is denied; a failed policy callback fails closed and
    // the denial names it (`failure`).
    let access_denied = |source: &str| -> Option<Option<u64>> {
        if let Some(control) = access_control {
            denied_by(control.check_access(calling_agent, source, target_tool, 0))
        } else {
            (!policy
                .map(|policy| policy.check_access_with_target(calling_agent, target_tool, source))
                .unwrap_or(true))
            .then_some(None)
        }
    };
    let resolve_bytes = |source: &str, bytes: Vec<u8>| -> Result<serde_json::Value, String> {
        match String::from_utf8(bytes) {
            Ok(text) => Ok(serde_json::Value::String(sanitize_resolved(source, &text)?)),
            Err(error) if policy.is_none() && access_control.is_none() => {
                Ok(serde_json::Value::Array(
                    error.into_bytes().into_iter().map(serde_json::Value::from).collect(),
                ))
            }
            Err(_) => Err(format!(
                "DataPlanePolicyError: binary payload from '{source}' cannot be sanitized before invoking '{target_tool}'"
            )),
        }
    };
    match val {
        serde_json::Value::String(s) => {
            if s.starts_with("$SOURCE_DATA:") {
                let key = s.strip_prefix("$SOURCE_DATA:").unwrap();
                if let Some(failure) = access_denied(key) {
                    return Err(callback_failure::tag_optional(failure, format!(
                        "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access register '{}'",
                        calling_agent, target_tool, key
                    )));
                }
                if let Some(v) = source_data.get(key).or_else(|| inherited_data.get(key)) {
                    let sanitized = sanitize_resolved(key, v)?;
                    return Ok(serde_json::Value::String(sanitized));
                }
                return Err(format!("MissingHandleError: Register '{}' is empty or unregistered before invoking '{}'", s, target_tool));
            }
            if s == "$SOURCE_DATA" {
                if !source_data.is_empty() {
                    if source_data.len() == 1 {
                        let k = source_data.keys().next().unwrap();
                        if let Some(failure) = access_denied(k) {
                            return Err(callback_failure::tag_optional(failure, format!(
                                "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access register '{}'",
                                calling_agent, target_tool, k
                            )));
                        }
                        let raw = source_data.get(k).unwrap();
                        let sanitized = sanitize_resolved(k, raw)?;
                        return Ok(serde_json::Value::String(sanitized));
                    } else {
                        let mut candidates: Vec<&str> =
                            source_data.keys().map(|s| s.as_str()).collect();
                        candidates.sort();
                        return Ok(serde_json::Value::String(format!(
                            "Error: Ambiguous $SOURCE_DATA reference with multiple eligible local sources: [{}]. Use explicit $SOURCE_DATA:<tool_name>.",
                            candidates.join(", ")
                        )));
                    }
                } else if !inherited_data.is_empty() {
                    if inherited_data.len() == 1 {
                        let k = inherited_data.keys().next().unwrap();
                        if let Some(failure) = access_denied(k) {
                            return Err(callback_failure::tag_optional(failure, format!(
                                "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access register '{}'",
                                calling_agent, target_tool, k
                            )));
                        }
                        let raw = inherited_data.get(k).unwrap();
                        let sanitized = sanitize_resolved(k, raw)?;
                        return Ok(serde_json::Value::String(sanitized));
                    } else {
                        let mut candidates: Vec<&str> =
                            inherited_data.keys().map(|s| s.as_str()).collect();
                        candidates.sort();
                        return Ok(serde_json::Value::String(format!(
                            "Error: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: [{}]. Use explicit $SOURCE_DATA:<tool_name>.",
                            candidates.join(", ")
                        )));
                    }
                } else {
                    return Err(format!("MissingHandleError: Bare handle '$SOURCE_DATA' cannot be resolved: no local or inherited source registers available before invoking '{}'", target_tool));
                }
            }
            if s.starts_with("$REF:") {
                if let Some(failure) = access_denied(s) {
                    return Err(callback_failure::tag_optional(failure, format!(
                        "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access ref '{}'",
                        calling_agent, target_tool, s
                    )));
                }
                if let Some(ot) = object_table {
                    if let Some(resolved) = ot.get(s) {
                        return resolve_bytes(s, resolved);
                    }
                }
                return Err(format!("MissingHandleError: Reference '{}' not found or expired in ObjectTable before invoking '{}'", s, target_tool));
            }
            if s.starts_with("$BLOB:") {
                if let Some(failure) = access_denied(s) {
                    return Err(callback_failure::tag_optional(failure, format!(
                        "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access handle '{}'",
                        calling_agent, target_tool, s
                    )));
                }
                if let Some(bt) = blob_table {
                    if let Some(resolved) = bt.get(s) {
                        return resolve_bytes(s, resolved);
                    }
                }
                return Err(format!("MissingHandleError: Blob handle '{}' cannot be resolved in BlobTable before invoking '{}'", s, target_tool));
            }
            if s.starts_with("$DATA:") {
                if let Some(failure) = access_denied(s) {
                    return Err(callback_failure::tag_optional(failure, format!(
                        "DataPlanePolicyViolationError: Access denied: {} calling {} cannot access handle '{}'",
                        calling_agent, target_tool, s
                    )));
                }
                let blob_key = s.replace("$DATA:", "$BLOB:");
                if let Some(bt) = blob_table {
                    if let Some(resolved) = bt.get(s).or_else(|| bt.get(&blob_key)) {
                        return resolve_bytes(s, resolved);
                    }
                }
                if let Some(ot) = object_table {
                    if let Some(resolved) = ot.get(s) {
                        return resolve_bytes(s, resolved);
                    }
                }
                return Err(format!("MissingHandleError: Data handle '{}' cannot be resolved in BlobTable or ObjectTable before invoking '{}'", s, target_tool));
            }
            Ok(val.clone())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(
                    k.clone(),
                    dereference_json_value_with_access_control(
                        v,
                        source_data,
                        inherited_data,
                        blob_table,
                        object_table,
                        policy,
                        access_control,
                        calling_agent,
                        target_tool,
                    )?,
                );
            }
            Ok(serde_json::Value::Object(out))
        }
        serde_json::Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                out.push(dereference_json_value_with_access_control(
                    v,
                    source_data,
                    inherited_data,
                    blob_table,
                    object_table,
                    policy,
                    access_control,
                    calling_agent,
                    target_tool,
                )?);
            }
            Ok(serde_json::Value::Array(out))
        }
        _ => Ok(val.clone()),
    }
}

/// Enforce Rust data-plane policy while leaving host-owned handles intact for
/// language adapters that need to resolve opaque native objects.
#[allow(dead_code)]
pub(super) fn validate_host_handle_access(
    value: &serde_json::Value,
    source_data: &HashMap<String, String>,
    inherited_data: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    access_control: Option<&dyn crate::permissions::DataPlaneAccessControl>,
    calling_agent: &str,
    target_tool: &str,
) -> Result<(), String> {
    try_validate_host_handle_access(
        value,
        source_data,
        inherited_data,
        policy,
        access_control,
        calling_agent,
        target_tool,
    )
    .map_err(|error| error.to_string())
}

/// Typed counterpart to [`validate_host_handle_access`]. It checks policy but
/// intentionally does not resolve opaque references: host adapters retain that
/// responsibility so they can preserve native object identity.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_validate_host_handle_access(
    value: &serde_json::Value,
    source_data: &HashMap<String, String>,
    inherited_data: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    access_control: Option<&dyn crate::permissions::DataPlaneAccessControl>,
    calling_agent: &str,
    target_tool: &str,
) -> Result<(), HostHandleAccessError> {
    if policy.is_none() && access_control.is_none() {
        return Ok(());
    }
    match value {
        serde_json::Value::String(handle) => {
            let source = if let Some(source) = handle.strip_prefix("$SOURCE_DATA:") {
                Some(source)
            } else if handle == "$SOURCE_DATA" {
                if source_data.len() == 1 {
                    source_data.keys().next().map(String::as_str)
                } else if source_data.is_empty() && inherited_data.len() == 1 {
                    inherited_data.keys().next().map(String::as_str)
                } else {
                    None // The host adapter reports missing/ambiguous references.
                }
            } else if ["$REF:", "$BLOB:", "$DATA:"]
                .iter()
                .any(|prefix| handle.starts_with(prefix))
            {
                Some(handle.as_str())
            } else {
                None
            };
            if let Some(source) = source {
                let denied = if let Some(control) = access_control {
                    denied_by(control.check_access(calling_agent, source, target_tool, 0))
                } else if let Some(policy) = policy {
                    (!policy.check_access_with_target(calling_agent, target_tool, source))
                        .then_some(None)
                } else {
                    None
                };
                if let Some(callback_failure) = denied {
                    let resource = if handle.starts_with("$SOURCE_DATA") {
                        "register"
                    } else {
                        "handle"
                    };
                    return Err(HostHandleAccessError::Denied {
                        calling_agent: calling_agent.to_string(),
                        target_tool: target_tool.to_string(),
                        resource: resource.to_string(),
                        handle: source.to_string(),
                        callback_failure,
                    });
                }
            }
            Ok(())
        }
        serde_json::Value::Array(values) => {
            for value in values {
                try_validate_host_handle_access(
                    value,
                    source_data,
                    inherited_data,
                    policy,
                    access_control,
                    calling_agent,
                    target_tool,
                )?;
            }
            Ok(())
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                try_validate_host_handle_access(
                    value,
                    source_data,
                    inherited_data,
                    policy,
                    access_control,
                    calling_agent,
                    target_tool,
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_validate_host_handle_access_async<'a>(
    value: &'a serde_json::Value,
    source_data: &'a HashMap<String, String>,
    inherited_data: &'a HashMap<String, String>,
    _policy: Option<&'a crate::permissions::NativeDataPlanePolicy>,
    access_control: &'a dyn crate::permissions::AsyncDataPlaneAccessControl,
    calling_agent: &'a str,
    target_tool: &'a str,
) -> BoxFuture<'a, Result<(), HostHandleAccessError>> {
    Box::pin(async move {
        match value {
            serde_json::Value::String(handle) => {
                let source = if let Some(source) = handle.strip_prefix("$SOURCE_DATA:") {
                    Some(source)
                } else if handle == "$SOURCE_DATA" {
                    if source_data.len() == 1 {
                        source_data.keys().next().map(String::as_str)
                    } else if source_data.is_empty() && inherited_data.len() == 1 {
                        inherited_data.keys().next().map(String::as_str)
                    } else {
                        None
                    }
                } else if ["$REF:", "$BLOB:", "$DATA:"]
                    .iter()
                    .any(|prefix| handle.starts_with(prefix))
                {
                    Some(handle.as_str())
                } else {
                    None
                };
                if let Some(source) = source {
                    let denied = match access_control
                        .check_access(calling_agent, source, target_tool, 0)
                        .await
                    {
                        Err(error) if error.starts_with("StreamCancelled:") => {
                            return Err(HostHandleAccessError::Cancelled);
                        }
                        decision => denied_by(decision),
                    };
                    if let Some(callback_failure) = denied {
                        let resource = if handle.starts_with("$SOURCE_DATA") {
                            "register"
                        } else {
                            "handle"
                        };
                        return Err(HostHandleAccessError::Denied {
                            calling_agent: calling_agent.to_string(),
                            target_tool: target_tool.to_string(),
                            resource: resource.to_string(),
                            handle: source.to_string(),
                            callback_failure,
                        });
                    }
                }
                Ok(())
            }
            serde_json::Value::Array(values) => {
                for item in values {
                    try_validate_host_handle_access_async(
                        item,
                        source_data,
                        inherited_data,
                        _policy,
                        access_control,
                        calling_agent,
                        target_tool,
                    )
                    .await?;
                }
                Ok(())
            }
            serde_json::Value::Object(values) => {
                for item in values.values() {
                    try_validate_host_handle_access_async(
                        item,
                        source_data,
                        inherited_data,
                        _policy,
                        access_control,
                        calling_agent,
                        target_tool,
                    )
                    .await?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    })
}

#[allow(clippy::too_many_arguments)] // Mirrors the recursive data-plane resolution inputs.
pub(super) fn try_dereference_source_registers_async<'a>(
    value: &'a serde_json::Value,
    local: &'a HashMap<String, String>,
    inherited: &'a HashMap<String, String>,
    policy: Option<&'a crate::permissions::NativeDataPlanePolicy>,
    access_control: &'a dyn crate::permissions::AsyncDataPlaneAccessControl,
    calling_agent: &'a str,
    target_tool: &'a str,
    source_register_access_already_validated: bool,
) -> BoxFuture<'a, Result<serde_json::Value, super::SourceRegisterResolutionError>> {
    Box::pin(async move {
        match value {
            serde_json::Value::String(reference)
                if reference == "$SOURCE_DATA" || reference.starts_with("$SOURCE_DATA:") =>
            {
                let key = if let Some(key) = reference.strip_prefix("$SOURCE_DATA:") {
                    key.to_string()
                } else if !local.is_empty() {
                    if local.len() != 1 {
                        let mut names: Vec<_> = local.keys().cloned().collect();
                        names.sort();
                        return Err(super::SourceRegisterResolutionError::AmbiguousLocal {
                            reference: reference.clone(),
                            sources: names,
                        });
                    }
                    local.keys().next().unwrap().clone()
                } else if !inherited.is_empty() {
                    if inherited.len() != 1 {
                        let mut names: Vec<_> = inherited.keys().cloned().collect();
                        names.sort();
                        return Err(super::SourceRegisterResolutionError::AmbiguousInherited {
                            reference: reference.clone(),
                            sources: names,
                        });
                    }
                    inherited.keys().next().unwrap().clone()
                } else {
                    String::new()
                };
                if key.is_empty() || !local.contains_key(&key) && !inherited.contains_key(&key) {
                    return Err(super::SourceRegisterResolutionError::Missing {
                        reference: reference.clone(),
                        target_tool: target_tool.to_string(),
                    });
                }
                if !source_register_access_already_validated {
                    if let Some(failure) = denied_by(
                        access_control
                            .check_access(calling_agent, &key, target_tool, 0)
                            .await,
                    ) {
                        return Err(super::SourceRegisterResolutionError::PolicyError {
                            message: callback_failure::tag_optional(
                                failure,
                                format!("Access denied: {calling_agent} calling {target_tool} cannot access register '{key}'"),
                            ),
                        });
                    }
                }
                let raw = local.get(&key).or_else(|| inherited.get(&key)).unwrap();
                let sanitized = access_control
                    .sanitize_payload(calling_agent, &key, target_tool, raw)
                    .await
                    .map_err(
                        |message| super::SourceRegisterResolutionError::PolicyError { message },
                    )?
                    .or_else(|| policy.map(|policy| policy.sanitize(raw)))
                    .unwrap_or_else(|| raw.clone());
                Ok(serde_json::Value::String(sanitized))
            }
            serde_json::Value::Array(values) => {
                let mut output = Vec::with_capacity(values.len());
                for item in values {
                    output.push(
                        try_dereference_source_registers_async(
                            item,
                            local,
                            inherited,
                            policy,
                            access_control,
                            calling_agent,
                            target_tool,
                            source_register_access_already_validated,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Array(output))
            }
            serde_json::Value::Object(values) => {
                let mut output = serde_json::Map::with_capacity(values.len());
                for (key, item) in values {
                    output.insert(
                        key.clone(),
                        try_dereference_source_registers_async(
                            item,
                            local,
                            inherited,
                            policy,
                            access_control,
                            calling_agent,
                            target_tool,
                            source_register_access_already_validated,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Object(output))
            }
            _ => Ok(value.clone()),
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dereference_json_value_with_async_access_control<'a>(
    value: &'a serde_json::Value,
    source_data: &'a HashMap<String, String>,
    inherited_data: &'a HashMap<String, String>,
    blob_table: Option<&'a BlobTable>,
    object_table: Option<&'a ObjectTable>,
    policy: Option<&'a crate::permissions::NativeDataPlanePolicy>,
    access_control: &'a dyn crate::permissions::AsyncDataPlaneAccessControl,
    calling_agent: &'a str,
    target_tool: &'a str,
) -> BoxFuture<'a, Result<serde_json::Value, String>> {
    Box::pin(async move {
        let resolve = |handle: &str| -> Result<Option<Vec<u8>>, String> {
            if handle.starts_with("$SOURCE_DATA:") {
                let key = handle.strip_prefix("$SOURCE_DATA:").unwrap();
                return source_data.get(key).or_else(|| inherited_data.get(key)).map(|value| value.as_bytes().to_vec())
                    .map(Some).ok_or_else(|| format!("MissingHandleError: Register '{handle}' is empty or unregistered before invoking '{target_tool}'"));
            }
            if handle == "$SOURCE_DATA" {
                let registers = if source_data.is_empty() {
                    inherited_data
                } else {
                    source_data
                };
                if registers.len() == 1 {
                    return Ok(registers
                        .values()
                        .next()
                        .map(|value| value.as_bytes().to_vec()));
                }
                if registers.len() > 1 {
                    let mut keys: Vec<_> = registers.keys().map(String::as_str).collect();
                    keys.sort();
                    return Ok(Some(format!("Error: Ambiguous $SOURCE_DATA reference with multiple eligible sources: [{}]. Use explicit $SOURCE_DATA:<tool_name>.", keys.join(", ")).into_bytes()));
                }
                return Err(format!("MissingHandleError: Bare handle '$SOURCE_DATA' cannot be resolved before invoking '{target_tool}'"));
            }
            if handle.starts_with("$REF:") {
                return object_table.and_then(|table| table.get(handle)).map(Some)
                    .ok_or_else(|| format!("MissingHandleError: Reference '{handle}' not found or expired in ObjectTable before invoking '{target_tool}'"));
            }
            if handle.starts_with("$BLOB:") {
                return blob_table.and_then(|table| table.get(handle)).map(Some)
                    .ok_or_else(|| format!("MissingHandleError: Blob handle '{handle}' cannot be resolved in BlobTable before invoking '{target_tool}'"));
            }
            if handle.starts_with("$DATA:") {
                let blob_key = handle.replace("$DATA:", "$BLOB:");
                return blob_table.and_then(|table| table.get(handle).or_else(|| table.get(&blob_key)))
                    .or_else(|| object_table.and_then(|table| table.get(handle))).map(Some)
                    .ok_or_else(|| format!("MissingHandleError: Data handle '{handle}' cannot be resolved in BlobTable or ObjectTable before invoking '{target_tool}'"));
            }
            Ok(None)
        };

        match value {
            serde_json::Value::String(handle) if handle.starts_with('$') => {
                if handle == "$SOURCE_DATA" {
                    if source_data.len() > 1 {
                        let mut candidates: Vec<&str> =
                            source_data.keys().map(String::as_str).collect();
                        candidates.sort();
                        return Ok(serde_json::Value::String(format!(
                            "Error: Ambiguous $SOURCE_DATA reference with multiple eligible local sources: [{}]. Use explicit $SOURCE_DATA:<tool_name>.",
                            candidates.join(", ")
                        )));
                    }
                    if source_data.is_empty() && inherited_data.len() > 1 {
                        let mut candidates: Vec<&str> =
                            inherited_data.keys().map(String::as_str).collect();
                        candidates.sort();
                        return Ok(serde_json::Value::String(format!(
                            "Error: Ambiguous $SOURCE_DATA reference with multiple eligible inherited sources: [{}]. Use explicit $SOURCE_DATA:<tool_name>.",
                            candidates.join(", ")
                        )));
                    }
                }
                let Some(raw_bytes) = resolve(handle)? else {
                    return Ok(value.clone());
                };
                let raw = String::from_utf8(raw_bytes).map_err(|_| format!(
                    "DataPlanePolicyError: binary payload from '{handle}' cannot be sanitized before invoking '{target_tool}'"
                ))?;
                let access_source = if let Some(key) = handle.strip_prefix("$SOURCE_DATA:") {
                    key.to_string()
                } else if handle == "$SOURCE_DATA" {
                    let registers = if source_data.is_empty() {
                        inherited_data
                    } else {
                        source_data
                    };
                    registers
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| handle.clone())
                } else {
                    handle.clone()
                };
                if let Some(failure) = denied_by(
                    access_control
                        .check_access(calling_agent, &access_source, target_tool, raw.len())
                        .await,
                ) {
                    return Err(callback_failure::tag_optional(
                        failure,
                        format!("DataPlanePolicyViolationError: Access denied: {calling_agent} calling {target_tool} cannot access handle '{handle}'"),
                    ));
                }
                let sanitized = access_control
                    .sanitize_payload(calling_agent, &access_source, target_tool, &raw)
                    .await
                    .map_err(|error| format!("DataPlanePolicyError: {error}"))?
                    .or_else(|| policy.map(|policy| policy.sanitize(&raw)))
                    .unwrap_or(raw);
                Ok(serde_json::Value::String(sanitized))
            }
            serde_json::Value::Object(map) => {
                let mut output = serde_json::Map::with_capacity(map.len());
                for (key, item) in map {
                    output.insert(
                        key.clone(),
                        dereference_json_value_with_async_access_control(
                            item,
                            source_data,
                            inherited_data,
                            blob_table,
                            object_table,
                            policy,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Object(output))
            }
            serde_json::Value::Array(items) => {
                let mut output = Vec::with_capacity(items.len());
                for item in items {
                    output.push(
                        dereference_json_value_with_async_access_control(
                            item,
                            source_data,
                            inherited_data,
                            blob_table,
                            object_table,
                            policy,
                            access_control,
                            calling_agent,
                            target_tool,
                        )
                        .await?,
                    );
                }
                Ok(serde_json::Value::Array(output))
            }
            _ => Ok(value.clone()),
        }
    })
}

/// Resolve only portable source-register references. Python's adapter still
/// owns `$REF:` identity and host-specific blob/object tables, but register
/// lookup, ambiguity and missing-handle decisions have one Rust implementation.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn dereference_source_registers(
    value: &serde_json::Value,
    local: &HashMap<String, String>,
    inherited: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    target_tool: &str,
) -> Result<serde_json::Value, String> {
    try_dereference_source_registers(value, local, inherited, policy, target_tool)
        .map_err(|error| error.to_string())
}

/// Typed counterpart to [`dereference_source_registers`].
pub(super) fn try_dereference_source_registers(
    value: &serde_json::Value,
    local: &HashMap<String, String>,
    inherited: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    target_tool: &str,
) -> Result<serde_json::Value, super::SourceRegisterResolutionError> {
    try_dereference_source_registers_inner(
        value,
        local,
        inherited,
        policy,
        None,
        "agent",
        target_tool,
    )
}

pub(super) fn try_dereference_source_registers_with_access_control(
    value: &serde_json::Value,
    local: &HashMap<String, String>,
    inherited: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    access_control: &dyn crate::permissions::DataPlaneAccessControl,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, super::SourceRegisterResolutionError> {
    try_dereference_source_registers_inner(
        value,
        local,
        inherited,
        policy,
        Some(access_control),
        calling_agent,
        target_tool,
    )
}

fn try_dereference_source_registers_inner(
    value: &serde_json::Value,
    local: &HashMap<String, String>,
    inherited: &HashMap<String, String>,
    policy: Option<&crate::permissions::NativeDataPlanePolicy>,
    access_control: Option<&dyn crate::permissions::DataPlaneAccessControl>,
    calling_agent: &str,
    target_tool: &str,
) -> Result<serde_json::Value, super::SourceRegisterResolutionError> {
    match value {
        serde_json::Value::String(reference)
            if reference == "$SOURCE_DATA" || reference.starts_with("$SOURCE_DATA:") =>
        {
            let key = if let Some(key) = reference.strip_prefix("$SOURCE_DATA:") {
                key.to_string()
            } else if !local.is_empty() {
                if local.len() != 1 {
                    let mut names: Vec<_> = local.keys().cloned().collect();
                    names.sort();
                    return Err(super::SourceRegisterResolutionError::AmbiguousLocal {
                        reference: reference.clone(),
                        sources: names,
                    });
                }
                local.keys().next().unwrap().clone()
            } else if !inherited.is_empty() {
                if inherited.len() != 1 {
                    let mut names: Vec<_> = inherited.keys().cloned().collect();
                    names.sort();
                    return Err(super::SourceRegisterResolutionError::AmbiguousInherited {
                        reference: reference.clone(),
                        sources: names,
                    });
                }
                inherited.keys().next().unwrap().clone()
            } else {
                String::new()
            };
            if key.is_empty() {
                return Err(super::SourceRegisterResolutionError::Missing {
                    reference: reference.clone(),
                    target_tool: target_tool.to_string(),
                });
            }
            let Some(raw) = local.get(&key).or_else(|| inherited.get(&key)) else {
                return Err(super::SourceRegisterResolutionError::Missing {
                    reference: reference.clone(),
                    target_tool: target_tool.to_string(),
                });
            };
            let sanitized = if let Some(control) = access_control {
                match control
                    .sanitize_payload(calling_agent, &key, target_tool, raw)
                    .map_err(
                        |message| super::SourceRegisterResolutionError::PolicyError { message },
                    )? {
                    Some(value) => value,
                    None => policy
                        .map(|policy| policy.sanitize(raw))
                        .unwrap_or_else(|| raw.clone()),
                }
            } else {
                policy
                    .map(|policy| policy.sanitize(raw))
                    .unwrap_or_else(|| raw.clone())
            };
            Ok(serde_json::Value::String(sanitized))
        }
        serde_json::Value::Array(values) => values
            .iter()
            .map(|item| {
                try_dereference_source_registers_inner(
                    item,
                    local,
                    inherited,
                    policy,
                    access_control,
                    calling_agent,
                    target_tool,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(values) => values
            .iter()
            .map(|(key, item)| {
                try_dereference_source_registers_inner(
                    item,
                    local,
                    inherited,
                    policy,
                    access_control,
                    calling_agent,
                    target_tool,
                )
                .map(|resolved| (key.clone(), resolved))
            })
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map(serde_json::Value::Object),
        _ => Ok(value.clone()),
    }
}

pub fn dereference_json_value(
    val: &serde_json::Value,
    source_data: &HashMap<String, String>,
    inherited_data: &HashMap<String, String>,
    blob_table: Option<&BlobTable>,
    object_table: Option<&ObjectTable>,
) -> serde_json::Value {
    dereference_json_value_with_policy(
        val,
        source_data,
        inherited_data,
        blob_table,
        object_table,
        None,
        "agent",
        "tool",
    )
    .unwrap_or_else(|_| val.clone())
}

#[cfg(test)]
mod host_handle_access_error_tests {
    use super::{
        dereference_json_value_with_access_control, dereference_source_registers,
        sanitize_literal_tool_arguments, sanitize_literal_tool_arguments_async,
        sanitize_resolved_secret_arguments, sanitize_resolved_secret_arguments_async,
        try_validate_host_handle_access, validate_host_handle_access, BlobTable, ObjectTable,
    };
    use crate::permissions::NativeDataPlanePolicy;
    use crate::runner::HostHandleAccessError;
    use std::collections::HashMap;

    #[test]
    fn binary_blob_and_object_references_resolve_as_json_byte_arrays() {
        let directory = tempfile::tempdir().unwrap();
        let blobs = BlobTable::new(Some(directory.path().join("blobs")));
        let blob_ref = blobs.store(&[255, 0]).unwrap();
        let objects = ObjectTable::new();
        let object_ref = objects.store(&[255, 0]).unwrap();
        let empty = HashMap::new();

        let blob = dereference_json_value_with_access_control(
            &serde_json::json!({"payload": blob_ref}),
            &empty,
            &empty,
            Some(&blobs),
            None,
            None,
            None,
            "agent",
            "inspect",
        )
        .unwrap();
        let object = dereference_json_value_with_access_control(
            &serde_json::json!({"payload": object_ref}),
            &empty,
            &empty,
            None,
            Some(&objects),
            None,
            None,
            "agent",
            "inspect",
        )
        .unwrap();

        assert_eq!(blob, serde_json::json!({"payload": [255, 0]}));
        assert_eq!(object, serde_json::json!({"payload": [255, 0]}));
    }

    struct SanitizingAccessControl;

    struct AsyncSanitizingAccessControl;

    #[async_trait::async_trait]
    impl crate::permissions::AsyncDataPlaneAccessControl for AsyncSanitizingAccessControl {
        async fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(true)
        }

        async fn sanitize_payload(
            &self,
            _calling_agent: &str,
            source_tool: &str,
            target_tool: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            Ok(Some(format!("{target_tool}:{source_tool}:{payload}")))
        }
    }

    impl crate::permissions::DataPlaneAccessControl for SanitizingAccessControl {
        fn check_access(
            &self,
            _calling_agent: &str,
            _source_tool: &str,
            _target_tool: &str,
            _payload_length: usize,
        ) -> Result<bool, String> {
            Ok(true)
        }

        fn sanitize_payload(
            &self,
            _calling_agent: &str,
            source_tool: &str,
            target_tool: &str,
            payload: &str,
        ) -> Result<Option<String>, String> {
            Ok(Some(format!("{target_tool}:{source_tool}:{payload}")))
        }
    }

    #[test]
    fn shared_access_control_sanitizes_resolved_source_registers() {
        let sources = HashMap::from([("vault".to_string(), "sensitive".to_string())]);
        let inherited = HashMap::new();
        let resolved = dereference_json_value_with_access_control(
            &serde_json::json!({"nested": ["$SOURCE_DATA:vault"]}),
            &sources,
            &inherited,
            None,
            None,
            None,
            Some(&SanitizingAccessControl),
            "agent",
            "safe_export",
        )
        .unwrap();
        assert_eq!(
            resolved,
            serde_json::json!({"nested": ["safe_export:vault:sensitive"]})
        );
    }

    #[test]
    fn shared_access_control_sanitizes_nested_literal_arguments_and_preserves_handles() {
        let arguments = serde_json::json!({
            "nested": ["alice@example.com", "$SOURCE_DATA:account", "[SECRET:deadbeef0000]"],
            "count": 2
        });
        let sanitized = sanitize_literal_tool_arguments(
            &arguments,
            &SanitizingAccessControl,
            "agent",
            "export",
        )
        .unwrap();
        assert_eq!(
            sanitized,
            serde_json::json!({
                "nested": [
                    "export::alice@example.com",
                    "$SOURCE_DATA:account",
                    "[SECRET:deadbeef0000]"
                ],
                "count": 2
            })
        );
    }

    #[test]
    fn shared_access_control_sanitizes_only_values_restored_from_secret_references() {
        let original = serde_json::json!({
            "literal": "already-sanitized",
            "secret": "[SECRET:deadbeef0000]",
            "source": "$SOURCE_DATA:account"
        });
        let resolved = serde_json::json!({
            "literal": "already-sanitized",
            "secret": "private-value",
            "source": "resolved-source"
        });
        let sanitized = sanitize_resolved_secret_arguments(
            &original,
            &resolved,
            &SanitizingAccessControl,
            "agent",
            "export",
        )
        .unwrap();
        assert_eq!(
            sanitized,
            serde_json::json!({
                "literal": "already-sanitized",
                "secret": "export::private-value",
                "source": "resolved-source"
            })
        );
    }

    #[tokio::test]
    async fn async_access_control_sanitizes_nested_literal_arguments() {
        let arguments = serde_json::json!({"nested": ["literal", "$REF:object"]});
        let sanitized = sanitize_literal_tool_arguments_async(
            &arguments,
            &AsyncSanitizingAccessControl,
            "agent",
            "export",
        )
        .await
        .unwrap();
        assert_eq!(
            sanitized,
            serde_json::json!({"nested": ["export::literal", "$REF:object"]})
        );
    }

    #[tokio::test]
    async fn async_access_control_sanitizes_only_values_restored_from_secret_references() {
        let original = serde_json::json!({
            "literal": "already-sanitized",
            "secret": "[SECRET:deadbeef0000]"
        });
        let resolved = serde_json::json!({
            "literal": "already-sanitized",
            "secret": "private-value"
        });
        let sanitized = sanitize_resolved_secret_arguments_async(
            &original,
            &resolved,
            &AsyncSanitizingAccessControl,
            "agent",
            "export",
        )
        .await
        .unwrap();
        assert_eq!(
            sanitized,
            serde_json::json!({
                "literal": "already-sanitized",
                "secret": "export::private-value"
            })
        );
    }

    #[tokio::test]
    async fn async_access_control_awaits_nested_register_policy_and_sanitizer() {
        let sources = HashMap::from([("vault".to_string(), "sensitive".to_string())]);
        let inherited = HashMap::new();
        let arguments = serde_json::json!({"nested": ["$SOURCE_DATA:vault"]});
        let resolved = super::dereference_json_value_with_async_access_control(
            &arguments,
            &sources,
            &inherited,
            None,
            None,
            None,
            &AsyncSanitizingAccessControl,
            "agent",
            "safe_export",
        )
        .await
        .unwrap();
        assert_eq!(
            resolved,
            serde_json::json!({"nested": ["safe_export:vault:sensitive"]})
        );
    }

    #[tokio::test]
    async fn async_binary_handle_is_a_policy_error_not_a_missing_handle() {
        let directory = tempfile::tempdir().unwrap();
        let blobs = BlobTable::new(Some(directory.path().join("blobs")));
        let blob_handle = blobs.store(&[255, 0]).unwrap();
        let objects = ObjectTable::new();
        let object_handle = objects.store(&[255, 0]).unwrap();
        let empty = HashMap::new();
        let blob_result = super::dereference_json_value_with_async_access_control(
            &serde_json::json!({"payload": blob_handle}),
            &empty,
            &empty,
            Some(&blobs),
            None,
            None,
            &AsyncSanitizingAccessControl,
            "agent",
            "inspect",
        )
        .await;
        assert_eq!(
            blob_result.unwrap_err(),
            format!("DataPlanePolicyError: binary payload from '{blob_handle}' cannot be sanitized before invoking 'inspect'")
        );

        let object_result = super::dereference_json_value_with_async_access_control(
            &serde_json::json!({"payload": object_handle}),
            &empty,
            &empty,
            None,
            Some(&objects),
            None,
            &AsyncSanitizingAccessControl,
            "agent",
            "inspect",
        )
        .await;
        assert_eq!(
            object_result.unwrap_err(),
            format!("DataPlanePolicyError: binary payload from '{object_handle}' cannot be sanitized before invoking 'inspect'")
        );
    }

    #[test]
    fn host_access_denial_is_typed_and_legacy_display_is_unchanged() {
        let sources = HashMap::new();
        let inherited = HashMap::new();
        let policy = NativeDataPlanePolicy::new(Vec::new(), "deny");
        let arguments = serde_json::json!({"nested": ["$REF:obj_private"]});

        let typed = try_validate_host_handle_access(
            &arguments,
            &sources,
            &inherited,
            Some(&policy),
            None,
            "planner",
            "read_private",
        )
        .unwrap_err();
        assert_eq!(
            typed,
            HostHandleAccessError::Denied {
                calling_agent: "planner".into(),
                target_tool: "read_private".into(),
                resource: "handle".into(),
                handle: "$REF:obj_private".into(),
                callback_failure: None,
            }
        );
        assert_eq!(
            typed.to_string(),
            "DataPlanePolicyViolationError: Access denied: planner calling read_private cannot access handle '$REF:obj_private'"
        );

        let legacy = validate_host_handle_access(
            &arguments,
            &sources,
            &inherited,
            Some(&policy),
            None,
            "planner",
            "read_private",
        )
        .unwrap_err();
        assert_eq!(legacy, typed.to_string());
    }

    #[test]
    fn unresolved_and_expired_handles_keep_legacy_errors() {
        let sources = HashMap::new();
        let inherited = HashMap::new();
        assert_eq!(
            dereference_source_registers(
                &serde_json::json!("$SOURCE_DATA:missing"),
                &sources,
                &inherited,
                None,
                "consumer",
            )
            .unwrap_err(),
            "MissingHandleError: Register '$SOURCE_DATA:missing' is empty or unregistered before invoking 'consumer'"
        );

        assert_eq!(
            dereference_json_value_with_access_control(
                &serde_json::json!("$REF:obj_expired"),
                &sources,
                &inherited,
                None,
                None,
                None,
                None,
                "planner",
                "consumer",
            )
            .unwrap_err(),
            "MissingHandleError: Reference '$REF:obj_expired' not found or expired in ObjectTable before invoking 'consumer'"
        );
    }
}

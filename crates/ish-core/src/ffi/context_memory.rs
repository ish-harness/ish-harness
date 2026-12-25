use super::{
    handles::{DurableStateBinding, UniversalHandleRegistry},
    next_handle,
};
use crate::context::{ContextEntry, ContextStore, DocumentIndex};
use crate::memory::{AgentsMdMemory, MemoryEntry, MemoryStore};
use crate::protocols::{context_read_file, context_write_file, offload_large_output};
use crate::search::{parse_skill_markdown, LwwScratchpad};
use crate::skills::{list_skill_subdir_files, read_skill_reference, SkillCatalog};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn normalize_scratchpad_entries(
    entries: &serde_json::Map<String, Value>,
    default_node_id: &str,
) -> Result<Vec<(String, Value, f64, String)>, String> {
    let mut normalized = Vec::with_capacity(entries.len());
    for (key, entry) in entries {
        let (value, timestamp, source_node) = if entry.is_object() && entry.get("value").is_some() {
            let timestamp = entry
                .get("timestamp")
                .and_then(Value::as_f64)
                .ok_or("LWW entries require a timestamp")?;
            let source_node = entry
                .get("node_id")
                .and_then(Value::as_str)
                .unwrap_or(default_node_id);
            if source_node.is_empty() {
                return Err("LWW entries require a non-empty node_id".into());
            }
            (entry["value"].clone(), timestamp, source_node)
        } else {
            let pair = entry
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or("LWW entries must be {value, timestamp, node_id} objects or legacy pairs")?;
            let timestamp = pair[1].as_f64().ok_or("LWW entries require a timestamp")?;
            (pair[0].clone(), timestamp, default_node_id)
        };
        if !timestamp.is_finite() {
            return Err("LWW entries require a finite timestamp".into());
        }
        normalized.push((key.clone(), value, timestamp, source_node.to_string()));
    }
    Ok(normalized)
}

/// The storage directory for a storage-backed context operation: the request's `storage_dir` when it
/// carries one (existing callers keep working), otherwise the directory the handle was created with.
fn effective_storage_dir(args: &Value, reg: &UniversalHandleRegistry) -> Option<String> {
    if let Some(Value::String(directory)) = args.get("storage_dir") {
        return Some(directory.clone());
    }
    let handle = args.get("handle").and_then(Value::as_str)?;
    reg.context_storage_dirs
        .get(handle)
        .map(|directory| directory.clone())
}

fn durable_binding(
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<Option<DurableStateBinding>, String> {
    let persistence_handle = args.get("persistence_handle").and_then(Value::as_str);
    let namespace = args.get("namespace").and_then(Value::as_str);
    match (persistence_handle, namespace) {
        (None, None) => Ok(None),
        (Some(handle), Some(namespace)) if !handle.is_empty() && !namespace.trim().is_empty() => {
            let persistence = reg
                .persistence
                .get(handle)
                .ok_or("Invalid persistence handle")?
                .clone();
            let lock_key = format!("{handle}\0{namespace}");
            let lock = reg
                .durable_state_locks
                .entry(lock_key)
                .or_insert_with(|| std::sync::Arc::new(parking_lot::Mutex::new(())))
                .clone();
            Ok(Some(DurableStateBinding {
                persistence,
                namespace: namespace.to_string(),
                lock,
            }))
        }
        (Some(_), Some(_)) => Err("persistence_handle and namespace must not be empty".into()),
        _ => Err("persistence_handle and namespace must be provided together".into()),
    }
}

fn durable_record_key(namespace: &str, key: &str) -> String {
    format!(
        "{}:{}",
        hex::encode(namespace.as_bytes()),
        hex::encode(key.as_bytes())
    )
}

fn records_in_namespace(
    binding: &DurableStateBinding,
    collection: &str,
) -> Result<Vec<Value>, String> {
    binding
        .persistence
        .query_app_records(
            collection,
            &BTreeMap::from([(
                "namespace".to_string(),
                Value::String(binding.namespace.clone()),
            )]),
        )
        .map_err(|error| error.to_string())
}

fn load_context(binding: &DurableStateBinding) -> Result<ContextStore, String> {
    let store = ContextStore::new();
    let entries = records_in_namespace(binding, "context_entries")?
        .into_iter()
        .filter_map(|record| record.get("entry").cloned())
        .map(serde_json::from_value::<ContextEntry>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Invalid persisted context entry: {error}"))?;
    store.import_entries(entries);
    Ok(store)
}

fn persist_context(context: &ContextStore, binding: &DurableStateBinding) -> Result<(), String> {
    let entries = context.export_entries();
    let mut desired = std::collections::HashSet::new();
    for entry in entries {
        let record_key = durable_record_key(&binding.namespace, &entry.key);
        desired.insert(record_key.clone());
        let record = json!({"namespace":binding.namespace,"revision":entry.revision,"key":entry.key,"entry":entry});
        binding
            .persistence
            .put_app_record("context_entries", &record_key, &record)
            .map_err(|error| error.to_string())?;
    }
    for record in records_in_namespace(binding, "context_entries")? {
        let Some(key) = record.get("key").and_then(Value::as_str) else {
            continue;
        };
        let record_key = durable_record_key(&binding.namespace, key);
        if !desired.contains(&record_key) {
            binding
                .persistence
                .delete_app_record("context_entries", &record_key)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn load_memory(binding: &DurableStateBinding, default_scope: &str) -> Result<MemoryStore, String> {
    let store = MemoryStore::with_default_scope(default_scope);
    let entries = records_in_namespace(binding, "memory_entries")?
        .into_iter()
        .filter_map(|record| record.get("entry").cloned())
        .map(serde_json::from_value::<MemoryEntry>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Invalid persisted memory entry: {error}"))?;
    store.import_entries(entries);
    Ok(store)
}

fn persist_memory(binding: &DurableStateBinding, memory: &MemoryStore) -> Result<(), String> {
    let entries = memory.export_entries();
    let mut desired = std::collections::HashSet::new();
    for entry in entries {
        let logical_key = format!("{}\0{}", entry.scope, entry.key);
        let record_key = durable_record_key(&binding.namespace, &logical_key);
        desired.insert(record_key.clone());
        let record = json!({"namespace":binding.namespace,"revision":1,"entry":entry});
        binding
            .persistence
            .put_app_record("memory_entries", &record_key, &record)
            .map_err(|error| error.to_string())?;
    }
    for record in records_in_namespace(binding, "memory_entries")? {
        let (Some(scope), Some(key)) = (
            record.pointer("/entry/scope").and_then(Value::as_str),
            record.pointer("/entry/key").and_then(Value::as_str),
        ) else {
            continue;
        };
        let record_key = durable_record_key(&binding.namespace, &format!("{scope}\0{key}"));
        if !desired.contains(&record_key) {
            binding
                .persistence
                .delete_app_record("memory_entries", &record_key)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn optional_expected_revision(args: &Value) -> Result<Option<u64>, String> {
    match args.get("expected_rev") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| "expected_rev must be a non-negative integer".to_string()),
    }
}

fn optional_nonnegative_usize(args: &Value, field: &str, default: usize) -> Result<usize, String> {
    match args.get(field) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| format!("{field} must be a non-negative integer")),
    }
}

/// The registered skills among `names` (in that order) as records a host turns into its skill objects:
/// `{name, description, content, directory}`; a name the catalog does not hold is skipped.
fn skill_records(catalog: &SkillCatalog, names: impl Iterator<Item = String>) -> Vec<Value> {
    let descriptions: BTreeMap<String, String> = catalog.list().into_iter().collect();
    names
        .filter_map(|name| {
            let content = catalog.get(&name)?;
            Some(json!({
                "description": descriptions.get(&name).cloned().unwrap_or_default(),
                "content": content,
                "directory": catalog.directory(&name).map(|path| path.to_string_lossy().into_owned()),
                "name": name,
            }))
        })
        .collect()
}

fn optional_usize(args: &Value, name: &str, default: usize) -> Result<usize, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| format!("{name} must be a non-negative integer")),
    }
}

fn optional_usize_value(args: &Value, name: &str) -> Result<Option<usize>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| format!("{name} must be a non-negative integer or null")),
    }
}

fn prompt_projection_string(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut escaped = value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    if quote == '\'' {
        escaped = escaped.replace('\'', "\\'");
    } else {
        escaped = escaped.replace('"', "\\\"");
    }
    format!("{quote}{escaped}{quote}")
}

fn prompt_projection_value(value: &Value, nested: bool) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) if nested => prompt_projection_string(text),
        Value::String(text) => text.clone(),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(|item| prompt_projection_value(item, true))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(values) => format!(
            "{{{}}}",
            // Keys in sorted order, whatever order the JSON map keeps.
            values
                .iter()
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .map(|(key, item)| format!(
                    "{}: {}",
                    prompt_projection_string(key),
                    prompt_projection_value(item, true)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn document_queries(args: &Value) -> Vec<(String, String)> {
    args.get("queries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|query| {
            (
                query
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("query")
                    .to_string(),
                query
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect()
}

/// The document tool output caps of a create request (`{prefix}max_output_chars`,
/// `{prefix}max_read_lines`, `{prefix}full_read_chars`); unset keeps the Rust defaults.
fn document_limits(args: &Value, prefix: &str) -> Result<crate::context::DocumentLimits, String> {
    Ok(crate::context::DocumentLimits {
        max_output_chars: super::overrides::positive_usize(
            args,
            &format!("{prefix}max_output_chars"),
        )?,
        max_read_lines: super::overrides::positive_usize(args, &format!("{prefix}max_read_lines"))?,
        full_read_chars: super::overrides::nonnegative_u64(
            args,
            &format!("{prefix}full_read_chars"),
        )?
        .map(|chars| usize::try_from(chars).unwrap_or(usize::MAX)),
    })
}

fn dispatch_document_index(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Result<Value, String> {
    match op {
        "document_index.create" => {
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .ok_or("source must be a string")?;
            let format_hint = args.get("format_hint").and_then(Value::as_str);
            let limits = document_limits(args, "")?;
            let handle = next_handle("document_index");
            reg.document_indexes.insert(
                handle.clone(),
                DocumentIndex::with_limits(source, format_hint, limits),
            );
            Ok(json!({
                "handle": handle,
                "max_output_chars": limits.max_output_chars(),
                "max_read_lines": limits.max_read_lines(),
                "full_read_chars": limits.full_read_chars()
            }))
        }
        "document_index.inspect"
        | "document_index.search"
        | "document_index.compare"
        | "document_index.read"
        | "document_index.stats" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let index = reg
                .document_indexes
                .get(handle)
                .ok_or("Invalid document index handle")?;
            let output = match op {
                "document_index.inspect" => index.inspect(),
                "document_index.search" => {
                    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                    index.search(query, optional_usize(args, "limit", 6)?)
                }
                "document_index.compare" => index.compare(
                    &document_queries(args),
                    optional_usize(args, "limit_each", 1)?,
                ),
                "document_index.read" => {
                    let start_line = optional_usize(args, "start_line", 1)?;
                    let end_line = optional_usize_value(args, "end_line")?;
                    let path = args.get("path").and_then(Value::as_str);
                    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
                    index
                        .read(start_line, end_line, path, full)
                        .map_err(|error| error.to_string())?
                }
                "document_index.stats" => {
                    return serde_json::from_str(&index.stats_json())
                        .map_err(|error| error.to_string());
                }
                _ => unreachable!("document index operation was already matched"),
            };
            Ok(json!({"output": output}))
        }
        _ => unreachable!("document index operation was already matched"),
    }
}

/// A failed formatted read of `key`: a missing key is `context_key_not_found`, with the host's
/// `Key '<key>' not found.` as details.message; any other failure keeps its text.
fn context_read_error(key: &str, error: crate::context::ContextError) -> String {
    match error {
        crate::context::ContextError::NotFound(_) => crate::ffi::coded_error_with_details(
            "context_key_not_found",
            &error,
            json!({"message": format!("Key '{key}' not found.")}),
        ),
        other => other.to_string(),
    }
}

/// Stable codes for the failures of the context and document-index operations, so hosts classify them
/// by code: a write that lost an optimistic-concurrency race (`Conflict on key ...`) is
/// `revision_conflict`; a missing key (`Key '<key>' not found in context store`) is
/// `context_key_not_found`; a rejected integer argument (`... must be a non-negative integer ...`) is
/// `invalid_argument`. Other failures keep their text and have no code.
fn context_error_code(op: &str, error: String) -> String {
    if !(op.starts_with("context.") || op.starts_with("document_index."))
        || error.starts_with(crate::ffi::CODED_ERROR_PREFIX)
        || error.starts_with(crate::ffi::INVALID_ARGUMENT_PREFIX)
    {
        return error;
    }
    if error.starts_with("Conflict on key") {
        crate::ffi::coded_error("revision_conflict", error)
    } else if error.starts_with("Key '") && error.ends_with("not found in context store") {
        crate::ffi::coded_error("context_key_not_found", error)
    } else if error.contains("must be a non-negative integer") {
        crate::ffi::invalid_argument(error)
    } else {
        error
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    dispatch_operation(op, args, reg)
        .map(|result| result.map_err(|error| context_error_code(op, error)))
}

fn dispatch_operation(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if matches!(
        op,
        "document_index.create"
            | "document_index.inspect"
            | "document_index.search"
            | "document_index.compare"
            | "document_index.read"
            | "document_index.stats"
    ) {
        return Some(dispatch_document_index(op, args, reg));
    }
    if !matches!(
        op,
        "context.create"
            | "context.set"
            | "context.get"
            | "context.has"
            | "context.delete"
            | "context.list"
            | "context.clear"
            | "context.prompt"
            | "context.prompt_projection"
            | "context.document.inspect"
            | "context.document.search"
            | "context.document.compare"
            | "context.document.read"
            | "context.document.stats"
            | "context.append"
            | "context.replace_lines"
            | "context.read_lines"
            | "context.read_bytes"
            | "context.read_formatted"
            | "context.search_formatted"
            | "context.list_formatted"
            | "context.agent_tools"
            | "context.tool_action"
            | "context.blackboard.action"
            | "context.grep"
            | "context.sections"
            | "context.section"
            | "context.project"
            | "context.patch"
            | "context.compact_messages"
            | "memory.create"
            | "memory.store"
            | "memory.get"
            | "memory.clear"
            | "memory.search"
            | "memory.recall"
            | "memory.prompt"
            | "memory.agent_tools"
            | "scratchpad.create"
            | "scratchpad.set"
            | "scratchpad.get"
            | "scratchpad.export"
            | "scratchpad.merge"
            | "scratchpad.normalize_entries"
            | "skills.create"
            | "skills.add_search_path"
            | "skills.remove"
            | "skills.register"
            | "skills.get"
            | "skills.list"
            | "skills.search"
            | "skills.prompt"
            | "skills.agent_tools"
            | "skills.activate"
            | "skills.activate_stateless"
            | "skills.activation.format"
            | "skills.deactivate"
            | "skills.active"
            | "skills.bind_tool"
            | "skills.activation.transition"
            | "agents_md.create"
            | "agents_md.load"
            | "agents_md.append"
            | "agents_md.append_pitfall"
            | "context.check_storage_path"
            | "context.storage.create"
            | "context.file.write"
            | "context.file.read"
            | "context.offload_output"
            | "skills.list_files"
            | "skills.read_reference"
            | "skills.parse_markdown"
    ) {
        return None;
    }

    Some((|| {
        let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
        let binding = if op.starts_with("context.") && op != "context.create" {
            reg.context_persistence
                .get(handle)
                .map(|binding| binding.clone())
        } else if op.starts_with("memory.") && op != "memory.create" {
            reg.memory_persistence
                .get(handle)
                .map(|binding| binding.clone())
        } else {
            None
        };
        let durable_state_lock = binding.as_ref().map(|binding| binding.lock.clone());
        let _durable_state_guard = durable_state_lock.as_ref().map(|lock| lock.lock());
        if let Some(binding) = binding.as_ref() {
            if op.starts_with("context.") {
                reg.contexts
                    .insert(handle.to_string(), load_context(binding)?);
            } else {
                let default_scope = reg
                    .memories
                    .get(handle)
                    .map(|memory| memory.default_scope().to_string())
                    .unwrap_or_else(|| "agent".to_string());
                reg.memories
                    .insert(handle.to_string(), load_memory(binding, &default_scope)?);
            }
        }
        let result = (|| match op {
            "context.create" => {
                let id = next_handle("context");
                let storage_dir = match args.get("storage_dir") {
                    None | Some(Value::Null) => None,
                    // Created and canonicalised up front, so file operations work on a new directory.
                    Some(Value::String(directory)) => Some(
                        crate::protocols::context_create_storage_dir(directory)?
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    Some(_) => return Err("storage_dir must be a string".into()),
                };
                let limits = document_limits(args, "document_")?;
                let binding = durable_binding(args, reg)?;
                let context = match &binding {
                    Some(binding) => load_context(binding)?,
                    None => ContextStore::new(),
                }
                .with_document_limits(limits);
                reg.contexts.insert(id.clone(), context);
                if let Some(binding) = binding {
                    reg.context_persistence.insert(id.clone(), binding);
                }
                if args.get("blackboard_only").and_then(Value::as_bool) == Some(true) {
                    reg.context_blackboard_only.insert(id.clone(), ());
                }
                let mut created = json!({"handle": id});
                created["document_max_output_chars"] = json!(limits.max_output_chars());
                created["document_max_read_lines"] = json!(limits.max_read_lines());
                created["document_full_read_chars"] = json!(limits.full_read_chars());
                if let Some(directory) = storage_dir {
                    created["storage_dir"] = json!(directory);
                    reg.context_storage_dirs.insert(id.clone(), directory);
                }
                Ok(created)
            }
            "context.set" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let value = args.get("value").cloned().unwrap_or(Value::Null);
                let author = args
                    .get("author")
                    .and_then(Value::as_str)
                    .unwrap_or("system");
                let description = args
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let timestamp = args.get("timestamp").and_then(Value::as_f64);
                let expected_rev = optional_expected_revision(args)?;
                let revision = context
                    .set_with_occ(key, value, author, description, timestamp, expected_rev)
                    .map_err(|error| error.to_string())?;
                Ok(json!({"stored": true, "revision": revision}))
            }
            "context.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"entry": context.get(key)}))
            }
            "context.has" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"exists": context.has(key)}))
            }
            "context.delete" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                // The deleted entry's revision is returned; a missing key is `deleted: false`
                // unless `expected_rev` or `require_existing` is given, which make it an error.
                let expected_rev = optional_expected_revision(args)?;
                let require_existing = args
                    .get("require_existing")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match context.delete_with_occ(key, "system", expected_rev) {
                    Ok(revision) => Ok(json!({"deleted": true, "revision": revision})),
                    Err(crate::context::ContextError::NotFound(_))
                        if expected_rev.is_none() && !require_existing =>
                    {
                        Ok(json!({"deleted": false, "revision": null}))
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
            "context.list" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                Ok(json!({"entries": context.list()}))
            }
            "context.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                context.clear();
                Ok(json!({"cleared": true}))
            }
            "context.prompt" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let include_context = args
                    .get("include_context")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut prompt = if include_context {
                    context.system_prompt_block()
                } else {
                    String::new()
                };
                if let Some(directory) =
                    effective_storage_dir(args, reg).filter(|directory| !directory.is_empty())
                {
                    let files = list_skill_subdir_files(&directory, ".")
                        .into_iter()
                        .take(10)
                        .collect::<Vec<_>>();
                    if !files.is_empty() {
                        if !prompt.is_empty() {
                            prompt.push_str("\n\n");
                        }
                        prompt.push_str(&format!("[Context Files: {}]", files.join(", ")));
                    }
                }
                Ok(json!({"prompt": prompt}))
            }
            "context.document.inspect" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"output": context.document_inspect(key).map_err(|e| e.to_string())?}))
            }
            "context.document.search" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = optional_usize(args, "limit", 6)?;
                Ok(
                    json!({"output": context.document_search(key, query, limit).map_err(|e| e.to_string())?}),
                )
            }
            "context.document.compare" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let queries = document_queries(args);
                let limit = optional_usize(args, "limit_each", 1)?;
                Ok(
                    json!({"output": context.document_compare(key, &queries, limit).map_err(|e| e.to_string())?}),
                )
            }
            "context.document.read" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let start_line = optional_usize(args, "start_line", 1)?;
                let end_line = optional_usize_value(args, "end_line")?;
                let path = args.get("path").and_then(Value::as_str);
                let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
                Ok(
                    json!({"output": context.document_read(key, start_line, end_line, path, full).map_err(|e| e.to_string())?}),
                )
            }
            "context.document.stats" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                serde_json::from_str(&context.document_stats(key).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())
            }
            "context.append" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                let author = args
                    .get("author")
                    .and_then(Value::as_str)
                    .unwrap_or("system");
                let expected_rev = optional_expected_revision(args)?;
                Ok(
                    json!({"revision": context.append(key, content, author, expected_rev).map_err(|e| e.to_string())?}),
                )
            }
            "context.replace_lines" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let start = optional_usize(args, "start_line", 1)?;
                let end = optional_usize(args, "end_line", start)?;
                let content = args
                    .get("replacement")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let author = args
                    .get("author")
                    .and_then(Value::as_str)
                    .unwrap_or("system");
                let expected_rev = optional_expected_revision(args)?;
                Ok(
                    json!({"revision": context.replace_lines(key, start, end, content, author, expected_rev).map_err(|e| e.to_string())?}),
                )
            }
            "context.read_lines" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let start = optional_usize(args, "start_line", 1)?;
                let end = optional_usize(args, "end_line", start)?;
                Ok(json!({"slice": context.read_line_range(key, start, end)}))
            }
            "context.read_bytes" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let offset = optional_usize(args, "offset", 0)?;
                let limit = optional_usize(args, "limit", 4096)?;
                Ok(json!({"slice": context.read_byte_slice(key, offset, limit)}))
            }
            "context.read_formatted" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let start = optional_usize(args, "start_line", 1)?;
                let end = optional_usize_value(args, "end_line")?;
                Ok(
                    json!({"output": context.read_formatted_slice(key, start, end).map_err(|error| context_read_error(key, error))?}),
                )
            }
            "context.search_formatted" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let use_regex = args
                    .get("use_regex")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let max_matches = optional_usize(args, "max_matches", 10)?;
                Ok(
                    json!({"output": context.search_formatted(key, query, use_regex, max_matches).map_err(|error| context_read_error(key, error))?}),
                )
            }
            "context.list_formatted" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                Ok(json!({"output": context.list_formatted()}))
            }
            "context.blackboard.action" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let agent = args
                    .get("agent_name")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                Ok(json!({"output": context.blackboard_action(args, agent)}))
            }
            "context.tool_action" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
                let agent = args
                    .get("agent_name")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                Ok(json!({"output": context.context_tool_action(tool, args, agent)}))
            }
            "context.agent_tools" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                if !reg.contexts.contains_key(handle) {
                    return Err("Invalid context handle".to_string());
                }
                // The context tools' own specs, without the operation bindings below.
                if let Some(include_artifact_tools) = args
                    .get("specs_only_with_artifacts")
                    .and_then(Value::as_bool)
                {
                    return Ok(
                        json!({"tools": ContextStore::agent_tool_specs(include_artifact_tools)}),
                    );
                }
                let agent = args
                    .get("agent_name")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                let default_key = args
                    .get("default_key")
                    .and_then(Value::as_str)
                    .or(Some("longbench_document"));
                let storage_dir = effective_storage_dir(args, reg);
                let storage_dir = storage_dir.as_deref();
                let mut tools = ContextStore::agent_tool_specs(storage_dir.is_some());
                let blackboard_only = args
                    .get("blackboard_only")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| reg.context_blackboard_only.contains_key(handle));
                if blackboard_only {
                    tools.retain(|descriptor| {
                        descriptor.get("name").and_then(Value::as_str) == Some("blackboard")
                    });
                }
                for descriptor in &mut tools {
                    let name = descriptor.get("name").and_then(Value::as_str).unwrap_or("");
                    let is_artifact_tool =
                        matches!(name, "write_artifact" | "read_artifact" | "list_artifacts");
                    let (operation, payload) = match name {
                        "blackboard" => {
                            let mut payload = json!({"handle":handle,"agent_name":agent});
                            if let (Some(key), Some(object)) =
                                (default_key, payload.as_object_mut())
                            {
                                object.insert("default_key".into(), Value::String(key.to_string()));
                            }
                            ("context.blackboard.action", payload)
                        }
                        "write_context" | "read_context" | "list_context" | "grep_context"
                        | "read_context_slice" => {
                            let mut payload =
                                json!({"handle":handle,"tool":name,"agent_name":agent});
                            if let (Some(key), Some(object)) =
                                (default_key, payload.as_object_mut())
                            {
                                object.insert("default_key".into(), Value::String(key.to_string()));
                            }
                            ("context.tool_action", payload)
                        }
                        "write_artifact" => (
                            "context.file.write",
                            json!({"storage_dir":storage_dir.unwrap_or("")}),
                        ),
                        "read_artifact" => (
                            "context.file.read",
                            json!({"storage_dir":storage_dir.unwrap_or("")}),
                        ),
                        "list_artifacts" => (
                            "skills.list_files",
                            json!({"skill_dir":storage_dir.unwrap_or(""),"subdir":"."}),
                        ),
                        _ => continue,
                    };
                    if let Some(object) = descriptor.as_object_mut() {
                        object.insert("operation".into(), Value::String(operation.to_string()));
                        object.insert("base_payload".into(), payload);
                        if is_artifact_tool {
                            // The listing's text is its `files` joined; the other tools answer `output`.
                            let field = if operation == "skills.list_files" {
                                "files"
                            } else {
                                "output"
                            };
                            object.insert("result_text_field".into(), Value::String(field.into()));
                        }
                    }
                }
                Ok(json!({"tools":tools}))
            }
            "context.grep" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
                let context_lines = optional_usize(args, "context_lines", 2)?;
                let max_matches = optional_usize(args, "max_matches", 20)?;
                Ok(
                    json!({"matches": context.grep(key, pattern, context_lines, max_matches).map_err(|error| match error {
                        // the pattern's own error, as `regex` words it
                        crate::context::ContextError::Regex(message) => message,
                        other => context_read_error(key, other),
                    })?}),
                )
            }
            "context.sections" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"output": context.list_sections(key).map_err(|e| e.to_string())?}))
            }
            "context.section" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let heading = args.get("heading").and_then(Value::as_str).unwrap_or("");
                let max_depth = optional_usize_value(args, "max_depth")?;
                let index = optional_usize_value(args, "index")?;
                let output = if heading.is_empty() {
                    context.list_sections(key)
                } else {
                    context.read_section(key, heading, max_depth, index)
                };
                Ok(json!({"output": output.map_err(|e| e.to_string())?}))
            }
            "context.project" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"output": context.project_json(key, path).map_err(|e| e.to_string())?}))
            }
            "context.patch" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let context = reg.contexts.get(handle).ok_or("Invalid context handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let content = args.get("content").cloned().unwrap_or(Value::Null);
                let content_json = serde_json::to_string(&content).map_err(|e| e.to_string())?;
                let author = args
                    .get("author")
                    .and_then(Value::as_str)
                    .unwrap_or("system");
                let expected_rev = optional_expected_revision(args)?;
                Ok(
                    json!({"revision": context.patch_json(key, path, &content_json, author, expected_rev).map_err(|e| e.to_string())?}),
                )
            }
            "context.compact_messages" => {
                let messages = args
                    .get("messages")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| format!("Invalid messages: {error}"))?
                    .unwrap_or_default();
                let max_messages = args
                    .get("max_messages")
                    .and_then(Value::as_u64)
                    .unwrap_or(40) as usize;
                let keep_first =
                    args.get("keep_first").and_then(Value::as_u64).unwrap_or(2) as usize;
                let keep_last =
                    args.get("keep_last").and_then(Value::as_u64).unwrap_or(20) as usize;
                serde_json::to_value(crate::context::compact_messages(
                    messages,
                    max_messages,
                    keep_first,
                    keep_last,
                ))
                .map_err(|e| e.to_string())
            }
            "memory.create" => {
                let id = next_handle("mem");
                let binding = durable_binding(args, reg)?;
                let default_scope = args
                    .get("default_scope")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                let memory = match &binding {
                    Some(binding) => load_memory(binding, default_scope)?,
                    None => MemoryStore::with_default_scope(default_scope),
                };
                reg.memories.insert(id.clone(), memory);
                if let Some(binding) = binding {
                    reg.memory_persistence.insert(id.clone(), binding);
                }
                Ok(json!({"handle": id, "default_scope": default_scope}))
            }
            "memory.store" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let mem = reg.memories.get(h).ok_or("Invalid memory handle")?;
                let scope = args
                    .get("scope")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| mem.default_scope());
                let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                mem.store(scope, key, content);
                Ok(json!({"ok": true}))
            }
            "memory.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg.memories.get(handle).ok_or("Invalid memory handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let scope = args.get("scope").and_then(Value::as_str);
                Ok(json!({"value": memory.get(key, scope)}))
            }
            "memory.clear" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg.memories.get(handle).ok_or("Invalid memory handle")?;
                memory.clear();
                Ok(json!({"cleared": true}))
            }
            "memory.search" => {
                let h = args.get("handle").and_then(|v| v.as_str()).unwrap_or("");
                let mem = reg.memories.get(h).ok_or("Invalid memory handle")?;
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let scope = args.get("scope").and_then(|v| v.as_str());
                let hits: Vec<Value> = mem
                    .search(q, scope)
                    .into_iter()
                    .map(|e| json!({"scope": e.scope, "key": e.key, "content": e.content}))
                    .collect();
                Ok(json!({"results": hits, "prompt_block": mem.get_system_prompt_block()}))
            }
            "memory.recall" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg.memories.get(handle).ok_or("Invalid memory handle")?;
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let scope = args.get("scope").and_then(Value::as_str);
                Ok(json!({"text": memory.recall_formatted(query, scope)}))
            }
            "memory.prompt" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg.memories.get(handle).ok_or("Invalid memory handle")?;
                Ok(json!({"prompt_block": memory.get_system_prompt_block()}))
            }
            "memory.agent_tools" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                if !reg.memories.contains_key(handle) {
                    return Err("Invalid memory handle".to_string());
                }
                Ok(json!({"tools": [
                    {
                        "name":"recall_memory", "operation":"memory.recall", "result_text_field":"text",
                        "description":"Search relevant saved memories",
                        "parameters":{"type":"object","properties":{"query":{"type":"string"},"scope":{"type":"string"}},"required":["query"]},
                        "base_payload":{"handle":handle}, "read_only":true,"parallel_safe":true,"mutates":false
                    },
                    {
                        "name":"persist_memory", "operation":"memory.store",
                        "description":"Save a memory for later use",
                        "parameters":{"type":"object","properties":{"key":{"type":"string"},"content":{"type":"string"},"scope":{"type":"string"}},"required":["key","content"]},
                        "base_payload":{"handle":handle}, "read_only":false,"parallel_safe":false,"mutates":true
                    }
                ]}))
            }

            "scratchpad.create" => {
                let node_id = args
                    .get("node_id")
                    .and_then(Value::as_str)
                    .filter(|node_id| !node_id.is_empty())
                    .unwrap_or("default");
                let id = next_handle("scratch");
                reg.scratchpads
                    .insert(id.clone(), LwwScratchpad::new(node_id));
                Ok(json!({"handle": id, "node_id": node_id}))
            }
            "scratchpad.set" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let scratch = reg
                    .scratchpads
                    .get(handle)
                    .ok_or("Invalid scratchpad handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let value = args
                    .get("value")
                    .cloned()
                    .unwrap_or(Value::Null)
                    .to_string();
                let timestamp = args
                    .get("timestamp")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
                scratch.set(key, &value, timestamp);
                Ok(json!({"stored": true}))
            }
            "scratchpad.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let scratch = reg
                    .scratchpads
                    .get(handle)
                    .ok_or("Invalid scratchpad handle")?;
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let raw = scratch.get(key);
                let value = raw
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                Ok(json!({"exists": raw.is_some(), "value": value}))
            }
            "scratchpad.export" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let scratch = reg
                    .scratchpads
                    .get(handle)
                    .ok_or("Invalid scratchpad handle")?;
                let values = scratch.export_entries().into_iter().map(|(key, (value, timestamp, node_id))| (key, json!({"value": serde_json::from_str::<Value>(&value).unwrap_or(Value::Null), "timestamp": timestamp, "node_id": node_id}))).collect::<serde_json::Map<_, _>>();
                Ok(Value::Object(values))
            }
            "scratchpad.merge" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let scratch = reg
                    .scratchpads
                    .get(handle)
                    .ok_or("Invalid scratchpad handle")?;
                // Entries without their own node id belong to the given node, else to this scratchpad's node.
                let node_id = args
                    .get("node_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&scratch.node_id)
                    .to_string();
                let entries = normalize_scratchpad_entries(
                    args.get("entries")
                        .and_then(Value::as_object)
                        .ok_or("entries must be an object")?,
                    &node_id,
                )?;
                let mut merged = 0;
                let mut applied = serde_json::Map::new();
                for (key, value, timestamp, source_node) in entries {
                    let value = value.to_string();
                    let before = scratch.get(&key);
                    let accepted =
                        scratch.merge_entry_if_newer(&key, &value, timestamp, &source_node);
                    if scratch.get(&key) != before {
                        merged += 1;
                    }
                    applied.insert(key, Value::Bool(accepted));
                }
                Ok(json!({"merged": merged, "applied": applied}))
            }
            "scratchpad.normalize_entries" => {
                let node_id = args
                    .get("node_id")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                let entries = args
                    .get("entries")
                    .and_then(Value::as_object)
                    .ok_or("entries must be an object")?;
                let normalized = normalize_scratchpad_entries(entries, node_id)?
                    .into_iter()
                    .map(|(key, value, timestamp, source_node)| {
                        json!({"key":key,"value":value,"timestamp":timestamp,"node_id":source_node})
                    })
                    .collect::<Vec<_>>();
                Ok(json!({"entries":normalized}))
            }
            "skills.create" => {
                let id = next_handle("skills");
                reg.skills.insert(id.clone(), SkillCatalog::new());
                Ok(json!({"handle": id}))
            }
            "skills.register" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                catalog.register(
                    args.get("name").and_then(Value::as_str).unwrap_or(""),
                    args.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    args.get("content").and_then(Value::as_str).unwrap_or(""),
                );
                Ok(json!({"registered": true}))
            }
            "skills.remove" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"removed": catalog.remove(name)}))
            }
            "skills.add_search_path" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let (loaded, diagnostics) = catalog.add_search_path(path);
                Ok(json!({"loaded": loaded, "diagnostics": diagnostics}))
            }
            "skills.get" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let skill_directory = args.get("skill_dir").and_then(Value::as_str);
                let content = match args.get("file_path").and_then(Value::as_str) {
                    Some(path) if catalog.get(name).is_some() => {
                        Some(catalog.get_reference(name, path)?)
                    }
                    Some(path) if skill_directory.is_some() => Some(
                        read_skill_reference(skill_directory.unwrap(), name, path)
                            .map_err(|(_, message)| message)?,
                    ),
                    Some(_) => None,
                    None => catalog.get(name).or_else(|| {
                        skill_directory.and_then(|directory| {
                            read_skill_reference(directory, name, "SKILL.md").ok()
                        })
                    }),
                };
                let mut result = json!({"content": content});
                if args.get("record").and_then(Value::as_bool) == Some(true) {
                    result["record"] =
                        json!(skill_records(&catalog, std::iter::once(name.to_string())).pop());
                }
                if args.get("file_path").and_then(Value::as_str).is_none() {
                    result["references"] = json!(skill_directory
                        .map(|directory| list_skill_subdir_files(directory, "references"))
                        .unwrap_or_else(|| catalog.list_references(name)));
                }
                Ok(result)
            }
            "skills.list" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let mut result = json!({"skills": catalog.list()});
                if args.get("records").and_then(Value::as_bool) == Some(true) {
                    let names = catalog.list().into_iter().map(|(name, _)| name);
                    result["records"] = json!(skill_records(&catalog, names));
                }
                Ok(result)
            }
            "skills.search" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = optional_usize(args, "limit", 10)?;
                let names = catalog.search(query, limit);
                let mut result = json!({"skills": names});
                if args.get("records").and_then(Value::as_bool) == Some(true) {
                    result["records"] = json!(skill_records(&catalog, names.into_iter()));
                }
                Ok(result)
            }
            "skills.prompt" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let max_items = optional_usize(args, "max_items", 40)?;
                let catalog_format = args
                    .get("catalog_format")
                    .and_then(Value::as_str)
                    .unwrap_or("standard");
                let prompt = catalog.get_catalog_prompt_with_format(max_items, catalog_format)?;
                Ok(json!({"prompt": prompt}))
            }
            "context.prompt_projection" => {
                let value = args
                    .get("value")
                    .ok_or_else(|| "value is required".to_string())?;
                Ok(json!({"value": prompt_projection_value(value, false)}))
            }
            "skills.agent_tools" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                if !reg.skills.contains_key(handle) {
                    return Err("Invalid skill catalog handle".to_string());
                }
                let max_active = match args.get("max_active") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(value)) => Some(
                        value
                            .as_u64()
                            .ok_or("max_active must be a non-negative integer or null")?
                            as usize,
                    ),
                    _ => return Err("max_active must be a non-negative integer or null".into()),
                };
                Ok(json!({"tools": [
                    {
                        "name":"search_skills", "operation":"skills.search",
                        "description":"Search skills by keyword",
                        "parameters":{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1}},"required":["query"]},
                        "base_payload":{"handle":handle}, "read_only":true,"parallel_safe":true,"mutates":false
                    },
                    {
                        "name":"read_skill", "operation":"skills.get",
                        "description":"Read skill instructions by name",
                        "parameters":{"type":"object","properties":{"name":{"type":"string"},"file_path":{"type":"string","description":"Optional relative path to a listed reference file"}},"required":["name"],"additionalProperties":false},
                        "base_payload":{"handle":handle}, "read_only":true,"parallel_safe":true,"mutates":false
                    },
                    {
                        "name":"activate_skill", "operation":"skills.activate",
                        "description":"Activate a skill and return its instructions. Use read_skill for reference files.",
                        "parameters":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},
                        "result_text_field":"content",
                        "base_payload":{"handle":handle,"max_active":max_active}, "read_only":false,"parallel_safe":false,"mutates":true
                    }
                ]}))
            }
            "skills.activate" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let max_active = match args.get("max_active") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(value)) => Some(
                        value
                            .as_u64()
                            .ok_or("max_active must be a non-negative integer or null")?
                            as usize,
                    ),
                    _ => return Err("max_active must be a non-negative integer or null".into()),
                };
                let activation = catalog
                    .activate(name, max_active)
                    .ok_or_else(|| format!("Skill '{name}' not found"))?;
                Ok(json!({
                    "name": activation.name,
                    "description": activation.description,
                    "content": activation.content,
                    "active_skills": activation.active_skills,
                    "evicted": activation.evicted
                }))
            }
            "skills.activate_stateless" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let description = catalog
                    .list()
                    .into_iter()
                    .find(|item| item.0 == name)
                    .map(|item| item.1)
                    .ok_or_else(|| format!("Skill '{name}' not found"))?;
                let content = catalog
                    .get(name)
                    .ok_or_else(|| format!("Skill '{name}' not found"))?;
                let active = args
                    .get("active_skills")
                    .and_then(Value::as_array)
                    .ok_or("active_skills must be an array")?;
                let active = active
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_owned)
                            .ok_or("active_skills must contain only strings")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let max_active = match args.get("max_active") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(number)) => Some(
                        number
                            .as_u64()
                            .ok_or("max_active must be a non-negative integer or null")?
                            as usize,
                    ),
                    _ => return Err("max_active must be a non-negative integer or null".into()),
                };
                let (active_skills, evicted) =
                    crate::skills::skill_activation_transition(&active, name, max_active, true);
                Ok(
                    json!({"name": name, "description": description, "content": content, "active_skills": active_skills, "evicted": evicted}),
                )
            }
            "skills.activation.format" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                let include_content = args
                    .get("include_content")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let tools = args
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let subagents = args
                    .get("subagents")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let memory = args.get("memory").and_then(Value::as_bool).unwrap_or(false);
                let block = if include_content && !content.is_empty() {
                    format!(
                        "### Active Skill: {name}\n(Path: `/skills/{name}/SKILL.md`)\n{content}"
                    )
                } else {
                    String::new()
                };
                let tool_names = tools
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                let subagent_names = subagents
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                Ok(json!({
                    "prompt_block": block,
                    "confirmation": format!("Successfully activated skill '{name}'. Tools: [{tool_names}], Subagents: [{subagent_names}], Memory: {}.", if memory { "Yes" } else { "No" })
                }))
            }
            "skills.deactivate" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                let name = args.get("name").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"active_skills": catalog.deactivate(name)}))
            }
            "skills.active" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let catalog = reg
                    .skills
                    .get(handle)
                    .ok_or("Invalid skill catalog handle")?;
                Ok(json!({"active_skills": catalog.active_skills()}))
            }
            "skills.bind_tool" => {
                // A tool bound to a catalog skill: an agent run exposes it only while the skill is
                // active in that catalog (requires_skill + skill_catalog_handle).
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                if !reg.skills.contains_key(handle) {
                    return Err("Invalid skill catalog handle".into());
                }
                let mut tool = match args.get("tool") {
                    Some(Value::Object(tool)) => tool.clone(),
                    Some(other) => {
                        return Err(super::invalid_type(format!(
                            "tool must be an object, got {}",
                            super::c_api::json_type_name(other)
                        )))
                    }
                    None => return Err(super::invalid_argument("tool is required")),
                };
                let skill_name = args
                    .get("skill_name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .ok_or_else(|| {
                        super::invalid_argument("skill_name must be a non-empty string")
                    })?;
                tool.insert("requires_skill".into(), json!(skill_name));
                tool.insert("skill_catalog_handle".into(), json!(handle));
                Ok(json!({"tool": tool}))
            }
            "skills.activation.transition" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("activate");
                let activate = match action {
                    "activate" => true,
                    "deactivate" => false,
                    _ => return Err("action must be 'activate' or 'deactivate'".into()),
                };
                let skill_name = args
                    .get("skill_name")
                    .and_then(Value::as_str)
                    .ok_or("skills.activation.transition requires skill_name")?;
                let active_values = args
                    .get("active_skills")
                    .and_then(Value::as_array)
                    .ok_or("skills.activation.transition requires active_skills array")?;
                let mut active_skills = Vec::with_capacity(active_values.len());
                for item in active_values {
                    active_skills.push(
                        item.as_str()
                            .ok_or("active_skills must contain only strings")?
                            .to_string(),
                    );
                }
                let max_active = match args.get("max_active") {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(value)) => Some(
                        value
                            .as_u64()
                            .ok_or("max_active must be a non-negative integer or null")?
                            as usize,
                    ),
                    _ => return Err("max_active must be a non-negative integer or null".into()),
                };
                let (active_skills, evicted) = crate::skills::skill_activation_transition(
                    &active_skills,
                    skill_name,
                    max_active,
                    activate,
                );
                Ok(json!({"active_skills": active_skills, "evicted": evicted}))
            }
            "agents_md.create" => {
                let path = args.get("path").and_then(Value::as_str);
                let file_path = args.get("file_path").and_then(Value::as_str);
                let id = next_handle("agentsmd");
                let memory = AgentsMdMemory::from_paths(path, file_path);
                let resolved_path = memory.path.clone();
                reg.agents_md.insert(id.clone(), memory);
                Ok(json!({"handle": id, "path": resolved_path}))
            }
            "agents_md.load" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg
                    .agents_md
                    .get(handle)
                    .ok_or("Invalid AGENTS.md handle")?;
                Ok(json!({"content": memory.load()}))
            }
            "agents_md.append" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg
                    .agents_md
                    .get(handle)
                    .ok_or("Invalid AGENTS.md handle")?;
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                memory.append(content);
                Ok(json!({"appended": true}))
            }
            "agents_md.append_pitfall" => {
                let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
                let memory = reg
                    .agents_md
                    .get(handle)
                    .ok_or("Invalid AGENTS.md handle")?;
                let pitfall = args.get("pitfall").and_then(Value::as_str).unwrap_or("");
                let context = args.get("context").and_then(Value::as_str).unwrap_or("");
                memory.append_pitfall(pitfall, context);
                Ok(json!({"appended": true}))
            }

            "context.check_storage_path" => {
                let root = effective_storage_dir(args, reg);
                let filename = args.get("filename").and_then(Value::as_str).unwrap_or("");
                Ok(
                    json!({"path": crate::context_check_storage_path_optional(root.as_deref(), filename)?.to_string_lossy()}),
                )
            }
            "context.storage.create" => {
                let root = args
                    .get("storage_dir")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(
                    json!({"path": crate::protocols::context_create_storage_dir(root)?.to_string_lossy()}),
                )
            }
            "context.file.write" => {
                let directory = effective_storage_dir(args, reg).unwrap_or_default();
                let directory = directory.as_str();
                let filename = args.get("filename").and_then(Value::as_str).unwrap_or("");
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                let path = context_write_file(directory, filename, content)?;
                Ok(
                    json!({"path": path,"output":format!("Written {}", Path::new(filename).file_name().and_then(|name| name.to_str()).unwrap_or(filename))}),
                )
            }
            "context.file.read" => {
                let directory = effective_storage_dir(args, reg).unwrap_or_default();
                let directory = directory.as_str();
                let filename = args.get("filename").and_then(Value::as_str).unwrap_or("");
                // A missing artifact is `file_not_found`; any other failure keeps its text and has no code.
                let content = context_read_file(directory, filename).map_err(|error| {
                    if error.contains("not found") {
                        let details = json!({"message": error});
                        crate::ffi::coded_error_with_details("file_not_found", error, details)
                    } else {
                        error
                    }
                })?;
                Ok(json!({"content": content,"output":content}))
            }
            "context.offload_output" => {
                let output = args
                    .get("output")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "output must be a string".to_string())?;
                let max_bytes = optional_nonnegative_usize(args, "max_bytes", 10_240)?;
                let directory = args
                    .get("directory")
                    .and_then(Value::as_str)
                    .unwrap_or(".offload");
                let entity_name = args
                    .get("entity_name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let span_id = args
                    .get("span_id")
                    .and_then(Value::as_str)
                    .unwrap_or("span");
                let preview_chars = optional_nonnegative_usize(args, "preview_chars", 500)?;
                Ok(
                    json!({"offloaded": offload_large_output(output, max_bytes, directory, entity_name, span_id, preview_chars)}),
                )
            }
            "skills.list_files" => {
                let directory = args.get("skill_dir").and_then(Value::as_str).unwrap_or("");
                let subdir = args
                    .get("subdir")
                    .and_then(Value::as_str)
                    .unwrap_or("references");
                let files = list_skill_subdir_files(directory, subdir);
                Ok(json!({"files": files}))
            }
            "skills.read_reference" => {
                let directory = args.get("skill_dir").and_then(Value::as_str).unwrap_or("");
                let name = args.get("skill_name").and_then(Value::as_str).unwrap_or("");
                let path = args
                    .get("relative_path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // `permission_denied` (a path outside the skill) or `file_not_found`; the message is
                // the same bare text in the error and in details.message.
                let content =
                    read_skill_reference(directory, name, path).map_err(|(code, message)| {
                        crate::ffi::coded_error_with_details(
                            code,
                            &message,
                            json!({"message": message}),
                        )
                    })?;
                Ok(json!({"content": content}))
            }
            "skills.parse_markdown" => {
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let (fm, body) = parse_skill_markdown(content);
                Ok(json!({"frontmatter": fm, "body": body}))
            }

            _ => unreachable!("filtered context/memory operation must match"),
        })();
        if result.is_ok() {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            if matches!(
                op,
                "context.set"
                    | "context.delete"
                    | "context.clear"
                    | "context.append"
                    | "context.replace_lines"
                    | "context.blackboard.action"
                    | "context.tool_action"
                    | "context.patch"
            ) {
                // Taken out of their maps first: the store may call the host, and no guard of a
                // map is held across that.
                let context = reg.contexts.get(handle).map(|context| context.clone());
                let binding = reg
                    .context_persistence
                    .get(handle)
                    .map(|binding| binding.clone());
                if let (Some(context), Some(binding)) = (context, binding) {
                    persist_context(&context, &binding)?;
                }
            }
            if matches!(op, "memory.store" | "memory.clear") {
                let memory = reg.memories.get(handle).map(|memory| memory.clone());
                let binding = reg
                    .memory_persistence
                    .get(handle)
                    .map(|binding| binding.clone());
                if let (Some(memory), Some(binding)) = (memory, binding) {
                    persist_memory(&binding, &memory)?;
                }
            }
        }
        result
    })())
}

#[cfg(test)]
mod tests {
    use super::dispatch;
    use crate::ffi::handles::UniversalHandleRegistry;
    use crate::persistence::SqliteWalLogger;
    use crate::runner::RunnerConfig;
    use serde_json::{json, Value};

    fn dispatch_ok(op: &str, args: Value, registry: &UniversalHandleRegistry) -> Value {
        dispatch(op, &args, registry)
            .expect("context/memory operation should be handled")
            .expect("context/memory operation should succeed")
    }

    #[test]
    fn scratchpad_create_normalizes_empty_node_id_in_rust() {
        let registry = UniversalHandleRegistry::default();
        let created = dispatch_ok("scratchpad.create", json!({"node_id": ""}), &registry);
        assert_eq!(created["node_id"], "default");

        let handle = created["handle"].as_str().unwrap();
        dispatch_ok(
            "scratchpad.set",
            json!({"handle": handle, "key": "k", "value": 1, "timestamp": 1.0}),
            &registry,
        );
        assert_eq!(
            dispatch_ok("scratchpad.export", json!({"handle": handle}), &registry)["k"]["node_id"],
            "default"
        );
    }

    #[test]
    fn context_memory_and_skill_operations_preserve_handle_lifecycles() {
        let registry = UniversalHandleRegistry::default();

        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "task", "value": {"id": 7}}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle": context, "key": "task"}),
                &registry
            )["entry"]["value"]["id"],
            7
        );
        assert_eq!(
            dispatch_ok(
                "context.delete",
                json!({"handle": context, "key": "task"}),
                &registry
            )["deleted"],
            true
        );

        let memory = dispatch_ok("memory.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "memory.store",
            json!({"handle": memory, "scope": "agent", "key": "policy", "content": "verify twice"}),
            &registry,
        );
        let matches = dispatch_ok(
            "memory.search",
            json!({"handle": memory, "query": "verify twice"}),
            &registry,
        );
        assert_eq!(matches["results"][0]["key"], "policy");
        let memory_tools = dispatch_ok("memory.agent_tools", json!({"handle": memory}), &registry);
        assert_eq!(memory_tools["tools"][0]["operation"], "memory.recall");
        assert_eq!(memory_tools["tools"][0]["result_text_field"], "text");
        assert_eq!(memory_tools["tools"][0]["base_payload"]["handle"], memory);
        assert_eq!(memory_tools["tools"][1]["mutates"], true);
        assert_eq!(
            dispatch_ok(
                "memory.recall",
                json!({"handle":memory,"query":"verify twice"}),
                &registry
            )["text"],
            "[AGENT] policy: verify twice"
        );
        assert!(
            dispatch_ok("memory.prompt", json!({"handle":memory}), &registry)["prompt_block"]
                .as_str()
                .unwrap()
                .contains("`policy`")
        );

        let scratch = dispatch_ok("scratchpad.create", json!({"node_id": "test"}), &registry)
            ["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "scratchpad.set",
            json!({"handle": scratch, "key": "counter", "value": 3, "timestamp": 1.0}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "scratchpad.get",
                json!({"handle": scratch, "key": "counter"}),
                &registry
            )["value"],
            3
        );
        let merged = dispatch_ok(
            "scratchpad.merge",
            json!({
                "handle": scratch,
                "node_id": "legacy-node",
                "entries": {"legacy": ["kept", 2.0]}
            }),
            &registry,
        );
        assert_eq!(merged["merged"], 1);
        assert_eq!(
            dispatch_ok("scratchpad.export", json!({"handle": scratch}), &registry)["legacy"],
            json!({"value":"kept", "timestamp":2.0, "node_id":"legacy-node"})
        );
        assert_eq!(
            dispatch_ok(
                "scratchpad.get",
                json!({"handle": scratch, "key": "missing"}),
                &registry
            ),
            json!({"exists":false,"value":null})
        );
        assert_eq!(
            dispatch_ok(
                "scratchpad.get",
                json!({"handle": scratch, "key": "counter"}),
                &registry
            )["exists"],
            true
        );

        let catalog = dispatch_ok("skills.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "skills.register",
            json!({"handle": catalog, "name": "release", "description": "release checks", "content": "Run tests before release."}),
            &registry,
        );
        let skill_read = dispatch_ok(
            "skills.get",
            json!({"handle": catalog, "name": "release"}),
            &registry,
        );
        assert_eq!(skill_read["content"], "Run tests before release.");
        assert_eq!(skill_read["references"], json!([]));
        let record = json!({"name": "release", "description": "release checks",
            "content": "Run tests before release.", "directory": null});
        let with_record = dispatch_ok(
            "skills.get",
            json!({"handle": catalog, "name": "release", "record": true}),
            &registry,
        );
        assert_eq!(with_record["record"], record);
        let missing = dispatch_ok(
            "skills.get",
            json!({"handle": catalog, "name": "absent", "record": true}),
            &registry,
        );
        assert_eq!(missing["record"], Value::Null);
        let listed = dispatch_ok(
            "skills.list",
            json!({"handle": catalog, "records": true}),
            &registry,
        );
        assert_eq!(listed["records"], json!([record.clone()]));
        let found = dispatch_ok(
            "skills.search",
            json!({"handle": catalog, "query": "release", "records": true}),
            &registry,
        );
        assert_eq!(found["records"], json!([record]));
        let skill_tools = dispatch_ok("skills.agent_tools", json!({"handle": catalog}), &registry);
        assert_eq!(skill_tools["tools"][0]["operation"], "skills.search");
        assert_eq!(skill_tools["tools"][1]["operation"], "skills.get");
        assert_eq!(skill_tools["tools"][2]["operation"], "skills.activate");
        assert_eq!(skill_tools["tools"][2]["result_text_field"], "content");
        dispatch_ok(
            "skills.register",
            json!({"handle": catalog, "name": "deploy", "description": "deployment", "content": "Deploy safely."}),
            &registry,
        );
        let activation = dispatch_ok(
            "skills.activate",
            json!({"handle": catalog, "name": "release", "max_active": 1}),
            &registry,
        );
        assert_eq!(activation["content"], "Run tests before release.");
        assert_eq!(activation["active_skills"], json!(["release"]));
        let activation = dispatch_ok(
            "skills.activate",
            json!({"handle": catalog, "name": "deploy", "max_active": 1}),
            &registry,
        );
        assert_eq!(activation["evicted"], json!(["release"]));
        assert_eq!(
            dispatch_ok("skills.active", json!({"handle": catalog}), &registry)["active_skills"],
            json!(["deploy"])
        );
        assert_eq!(
            dispatch_ok(
                "skills.deactivate",
                json!({"handle": catalog, "name": "deploy"}),
                &registry
            )["active_skills"],
            json!([])
        );
        let transition = dispatch_ok(
            "skills.activation.transition",
            json!({
                "action":"activate",
                "active_skills":["alpha","beta"],
                "skill_name":"gamma",
                "max_active":2
            }),
            &registry,
        );
        assert_eq!(transition["active_skills"], json!(["beta", "gamma"]));
        assert_eq!(transition["evicted"], json!(["alpha"]));
        let default_transition = dispatch_ok(
            "skills.activation.transition",
            json!({"active_skills":[],"skill_name":"delta"}),
            &registry,
        );
        assert_eq!(default_transition["active_skills"], json!(["delta"]));
        assert_eq!(default_transition["evicted"], json!([]));
        assert!(dispatch("skills.unknown", &json!({}), &registry).is_none());
    }

    #[test]
    fn prompt_projection_values_have_one_rust_owned_format() {
        let registry = UniversalHandleRegistry::default();
        let value = json!({
            "items": ["plain", "has'quote", true, null],
            "name": "Ada",
            "count": 2,
        });
        let response = dispatch_ok(
            "context.prompt_projection",
            json!({"value": value}),
            &registry,
        );
        assert_eq!(
            response["value"],
            "{'count': 2, 'items': ['plain', \"has'quote\", True, None], 'name': 'Ada'}"
        );
        assert_eq!(
            dispatch_ok(
                "context.prompt_projection",
                json!({"value": "plain text"}),
                &registry
            )["value"],
            "plain text"
        );
    }

    /// Rust resolves nothing about the Persistence a creator is given: the answer to `context.create` / `memory.create` carries no
    /// persistence member, with or without one, so a host keeps the Persistence object it passed and reads nothing back for it.
    #[test]
    fn a_creator_given_a_persistence_answers_no_persistence_member() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "test-wal".into(),
            SqliteWalLogger::in_memory().expect("SQLite memory logger"),
        );
        let given = json!({"persistence_handle":"test-wal","namespace":"tenant-a"});
        for op in ["context.create", "memory.create"] {
            for request in [given.clone(), json!({})] {
                let answer = dispatch_ok(op, request, &registry);
                assert!(answer.get("handle").is_some(), "{op}: {answer}");
                assert!(
                    answer.get("persistence_handle").is_none()
                        && answer.get("persistence").is_none(),
                    "{op} answers no persistence member: {answer}"
                );
            }
        }
    }

    #[test]
    fn context_and_memory_persist_in_namespaced_storage_and_reopen() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "test-wal".into(),
            SqliteWalLogger::in_memory().expect("SQLite memory logger"),
        );

        let first_context = dispatch_ok(
            "context.create",
            json!({"persistence_handle":"test-wal","namespace":"tenant-a"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle":first_context,"key":"profile","value":{"name":"Ada"},"author":"user"}),
            &registry,
        );
        let reopened_context = dispatch_ok(
            "context.create",
            json!({"persistence_handle":"test-wal","namespace":"tenant-a"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":reopened_context,"key":"profile"}),
                &registry,
            )["entry"]["value"]["name"],
            "Ada"
        );
        let isolated_context = dispatch_ok(
            "context.create",
            json!({"persistence_handle":"test-wal","namespace":"tenant-b"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":isolated_context,"key":"profile"}),
                &registry,
            )["entry"],
            Value::Null
        );

        let first_memory = dispatch_ok(
            "memory.create",
            json!({"default_scope":"user","persistence_handle":"test-wal","namespace":"user-42"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "memory.store",
            json!({"handle":first_memory,"scope":"profile","key":"favorite_color","content":"blue"}),
            &registry,
        );
        let reopened_memory = dispatch_ok(
            "memory.create",
            json!({"default_scope":"user","persistence_handle":"test-wal","namespace":"user-42"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":reopened_memory,"scope":"profile","key":"favorite_color"}),
                &registry,
            )["value"],
            "blue"
        );
        let isolated_memory = dispatch_ok(
            "memory.create",
            json!({"default_scope":"user","persistence_handle":"test-wal","namespace":"user-99"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":isolated_memory,"scope":"profile","key":"favorite_color"}),
                &registry,
            )["value"],
            Value::Null
        );
    }

    #[test]
    fn durable_context_and_memory_handles_refresh_shared_namespace_before_writes() {
        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "shared-wal".into(),
            SqliteWalLogger::in_memory().expect("SQLite memory logger"),
        );
        let context_options = json!({"persistence_handle":"shared-wal","namespace":"shared"});
        let context_a = dispatch_ok("context.create", context_options.clone(), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let context_b = dispatch_ok("context.create", context_options, &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle":context_a,"key":"from_a","value":1}),
            &registry,
        );
        dispatch_ok(
            "context.set",
            json!({"handle":context_b,"key":"from_b","value":2}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":context_a,"key":"from_a"}),
                &registry
            )["entry"]["value"],
            1
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":context_a,"key":"from_b"}),
                &registry
            )["entry"]["value"],
            2
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":context_b,"key":"from_a"}),
                &registry
            )["entry"]["value"],
            1
        );

        let memory_options = json!({"persistence_handle":"shared-wal","namespace":"shared-memory"});
        let memory_a = dispatch_ok("memory.create", memory_options.clone(), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let memory_b = dispatch_ok("memory.create", memory_options, &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "memory.store",
            json!({"handle":memory_a,"scope":"agent","key":"from_a","content":"alpha"}),
            &registry,
        );
        dispatch_ok(
            "memory.store",
            json!({"handle":memory_b,"scope":"agent","key":"from_b","content":"beta"}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":memory_a,"scope":"agent","key":"from_a"}),
                &registry
            )["value"],
            "alpha"
        );
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":memory_a,"scope":"agent","key":"from_b"}),
                &registry
            )["value"],
            "beta"
        );
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":memory_b,"scope":"agent","key":"from_a"}),
                &registry
            )["value"],
            "alpha"
        );
    }

    #[test]
    fn context_and_memory_use_storage_connector_backend() {
        use crate::persistence::{InMemoryStorageConnector, OverflowPolicy, WalMode};
        use std::sync::Arc;

        let registry = UniversalHandleRegistry::default();
        registry.persistence.insert(
            "connector-wal".into(),
            SqliteWalLogger::from_connector(
                Arc::new(InMemoryStorageConnector::new()),
                WalMode::Memory,
                32,
                OverflowPolicy::Reject,
            ),
        );
        let context = dispatch_ok(
            "context.create",
            json!({"persistence_handle":"connector-wal","namespace":"connector-user"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle":context,"key":"working","value":{"n":2}}),
            &registry,
        );
        let reopened = dispatch_ok(
            "context.create",
            json!({"persistence_handle":"connector-wal","namespace":"connector-user"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle":reopened,"key":"working"}),
                &registry
            )["entry"]["value"]["n"],
            2
        );

        let memory = dispatch_ok(
            "memory.create",
            json!({"persistence_handle":"connector-wal","namespace":"connector-user"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "memory.store",
            json!({"handle":memory,"scope":"profile","key":"language","content":"Rust"}),
            &registry,
        );
        let reopened = dispatch_ok(
            "memory.create",
            json!({"persistence_handle":"connector-wal","namespace":"connector-user"}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            dispatch_ok(
                "memory.get",
                json!({"handle":reopened,"scope":"profile","key":"language"}),
                &registry
            )["value"],
            "Rust"
        );
    }

    #[test]
    fn agent_context_tool_handle_is_resolved_into_engine_config() {
        let registry = UniversalHandleRegistry::default();
        let handle = "context_for_agent";
        let context = crate::context::ContextStore::new();
        registry
            .contexts
            .insert(handle.to_string(), context.clone());
        let args = json!({
            "tools": [{
                "name": "write_context",
                "operation": "context.tool_action",
                "base_payload": {"handle": handle}
            }],
            "subagents": [{"name": "researcher"}]
        });
        let mut config = RunnerConfig::default();

        crate::ffi::configure_agent_handles(&args, &registry, &mut config)
            .expect("mounted context handle should resolve");
        let configured_context = config
            .context_store
            .as_ref()
            .expect("engine config should receive the cloned context store");
        configured_context.set("shared", json!("value"), "agent", "", None);

        assert_eq!(context.get("shared").unwrap().value, json!("value"));
        assert_eq!(config.context_publish_excluded_tools, vec!["researcher"]);
    }

    #[test]
    fn skill_search_and_prompt_reject_negative_limits() {
        let registry = UniversalHandleRegistry::default();
        let catalog = dispatch_ok("skills.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "skills.register",
            json!({
                "handle": catalog,
                "name": "release",
                "description": "release checks",
                "content": "Run tests before release."
            }),
            &registry,
        );

        // Omitted values keep the Rust defaults, while zero remains a valid limit.
        assert_eq!(
            dispatch_ok(
                "skills.search",
                json!({"handle": catalog, "query": "release"}),
                &registry,
            )["skills"],
            json!(["release"])
        );
        assert_eq!(
            dispatch_ok(
                "skills.search",
                json!({"handle": catalog, "query": "release", "limit": 0}),
                &registry,
            )["skills"],
            json!([])
        );
        let search_error = dispatch(
            "skills.search",
            &json!({"handle": catalog, "query": "release", "limit": -1}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(search_error, "limit must be a non-negative integer");

        assert!(
            dispatch_ok("skills.prompt", json!({"handle": catalog}), &registry,)["prompt"]
                .as_str()
                .unwrap()
                .contains("### Available Skills")
        );
        assert!(dispatch_ok(
            "skills.prompt",
            json!({"handle": catalog, "max_items": 0}),
            &registry,
        )["prompt"]
            .as_str()
            .unwrap()
            .contains("1 skills cataloged"));
        let prompt_error = dispatch(
            "skills.prompt",
            &json!({"handle": catalog, "max_items": -1}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(prompt_error, "max_items must be a non-negative integer");
    }

    #[test]
    fn context_delete_operation_supports_expected_revision() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "entry", "value": "value"}),
            &registry,
        );

        assert!(dispatch(
            "context.delete",
            &json!({"handle": context, "key": "entry", "expected_rev": 2}),
            &registry
        )
        .unwrap()
        .is_err());
        assert!(dispatch(
            "context.delete",
            &json!({"handle": context, "key": "entry", "expected_rev": -1}),
            &registry
        )
        .unwrap()
        .is_err());
        assert_eq!(
            dispatch_ok(
                "context.has",
                json!({"handle": context, "key": "entry"}),
                &registry
            )["exists"],
            true
        );
        let deleted = dispatch_ok(
            "context.delete",
            json!({"handle": context, "key": "entry", "expected_rev": 1}),
            &registry,
        );
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["revision"], 1);
        assert_eq!(
            dispatch_ok(
                "context.delete",
                json!({"handle": context, "key": "entry"}),
                &registry
            )["deleted"],
            false
        );
        assert!(dispatch(
            "context.delete",
            &json!({"handle": context, "key": "entry", "require_existing": true}),
            &registry
        )
        .unwrap()
        .is_err());
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "again", "value": "value"}),
            &registry,
        );
        let unconditional = dispatch_ok(
            "context.delete",
            json!({"handle": context, "key": "again", "require_existing": true}),
            &registry,
        );
        assert_eq!(unconditional, json!({"deleted": true, "revision": 1}));

        for include in [false, true] {
            let specs = dispatch_ok(
                "context.agent_tools",
                json!({"handle": context, "specs_only_with_artifacts": include}),
                &registry,
            );
            assert_eq!(
                specs["tools"],
                Value::Array(crate::context::ContextStore::agent_tool_specs(include))
            );
        }
    }

    #[test]
    fn context_set_operation_supports_expected_revision_and_create_if_absent() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let created = dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "entry", "value": "one", "expected_rev": 0}),
            &registry,
        );
        assert_eq!(created["revision"], 1);
        assert!(dispatch(
            "context.set",
            &json!({"handle": context, "key": "entry", "value": "stale", "expected_rev": 0}),
            &registry
        )
        .unwrap()
        .is_err());
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle": context, "key": "entry"}),
                &registry
            )["entry"]["value"],
            "one"
        );
        let updated = dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "entry", "value": "two", "expected_rev": 1}),
            &registry,
        );
        assert_eq!(updated["revision"], 2);
        assert!(dispatch(
            "context.set",
            &json!({"handle": context, "key": "entry", "value": "bad", "expected_rev": -1}),
            &registry
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn context_mutations_reject_malformed_expected_revision_without_writing() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "notes", "value": "alpha\nbeta"}),
            &registry,
        );
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "config", "value": {"rate": 1}}),
            &registry,
        );

        for (operation, payload) in [
            (
                "context.append",
                json!({"key":"notes", "content":"gamma", "expected_rev":-1}),
            ),
            (
                "context.replace_lines",
                json!({"key":"notes", "start_line":1, "end_line":1, "replacement":"bad", "expected_rev":"1"}),
            ),
            (
                "context.patch",
                json!({"key":"config", "path":"rate", "content":2, "expected_rev":-1}),
            ),
        ] {
            let mut payload = payload;
            payload["handle"] = json!(context);
            assert!(
                dispatch(operation, &payload, &registry).unwrap().is_err(),
                "{operation} accepted malformed expected_rev"
            );
        }

        let blackboard = dispatch_ok(
            "context.blackboard.action",
            json!({"handle": context, "action":"append", "key":"notes", "content":"gamma", "expected_rev":-1}),
            &registry,
        );
        assert!(blackboard["output"]
            .as_str()
            .unwrap()
            .contains("expected_rev must be a non-negative integer"));
        let tool_action = dispatch_ok(
            "context.tool_action",
            json!({"handle": context, "tool":"write_context", "key":"notes", "value":"bad", "expected_rev":-1}),
            &registry,
        );
        assert!(tool_action["output"]
            .as_str()
            .unwrap()
            .contains("expected_rev must be a non-negative integer"));
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle": context, "key": "notes"}),
                &registry
            )["entry"]["value"],
            "alpha\nbeta"
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle": context, "key": "config"}),
                &registry
            )["entry"]["value"]["rate"],
            1
        );
    }

    #[test]
    fn context_document_retrieval_is_available_through_the_shared_ffi() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({
                "handle": context,
                "key": "config",
                "value": "service:\n  name: ledger\n  retries: 4\n"
            }),
            &registry,
        );

        let inspected = dispatch_ok(
            "context.document.inspect",
            json!({"handle": context, "key": "config"}),
            &registry,
        );
        assert!(inspected["output"]
            .as_str()
            .unwrap()
            .contains("format=yaml"));

        let compared = dispatch_ok(
            "context.document.compare",
            json!({
                "handle": context,
                "key": "config",
                "queries": [
                    {"label": "name", "query": "ledger"},
                    {"label": "retries", "query": "retries four"}
                ],
                "limit_each": 1
            }),
            &registry,
        );
        assert!(compared["output"].as_str().unwrap().contains("name:"));
        assert!(compared["output"].as_str().unwrap().contains("ledger"));

        let path_read = dispatch_ok(
            "context.document.read",
            json!({"handle": context, "key": "config", "path": "service.name"}),
            &registry,
        );
        assert!(path_read["output"].as_str().unwrap().contains("ledger"));

        let stats = dispatch_ok(
            "context.document.stats",
            json!({"handle": context, "key": "config"}),
            &registry,
        );
        assert_eq!(stats["format"], "yaml");
    }

    #[test]
    fn document_index_preserves_retrieval_state_until_the_handle_closes() {
        let invoke = |operation: &str, request: Value| -> Value {
            serde_json::from_str(&super::super::ish_invoke_json(
                operation,
                &request.to_string(),
            ))
            .unwrap()
        };
        let source = "service:\n  name: ledger\n  retries: 4\n";
        let created = invoke("document_index.create", json!({"source": source}));
        let handle = created["data"]["handle"].as_str().unwrap();
        let index = json!({"handle": handle});

        let inspected = invoke("document_index.inspect", index.clone());
        assert!(inspected["data"]["output"]
            .as_str()
            .unwrap()
            .contains("format=yaml"));
        let searched = invoke(
            "document_index.search",
            json!({"handle": handle, "query": "ledger"}),
        );
        assert!(searched["data"]["output"]
            .as_str()
            .unwrap()
            .contains("ledger"));
        let compared = invoke(
            "document_index.compare",
            json!({"handle": handle, "queries": [{"label": "name", "query": "ledger"}]}),
        );
        assert!(compared["data"]["output"]
            .as_str()
            .unwrap()
            .contains("name:"));
        let read = invoke(
            "document_index.read",
            json!({"handle": handle, "path": "service.name"}),
        );
        assert_eq!(read["data"]["output"], "path=service.name\n\"ledger\"");
        assert_eq!(
            invoke(
                "document_index.read",
                json!({"handle": handle, "full": true})
            )["data"]["output"],
            source
        );
        assert_eq!(
            invoke(
                "document_index.search",
                json!({"handle": handle, "query": "ledger", "limit": -1}),
            )["error"],
            "limit must be a non-negative integer"
        );

        let stats = invoke("document_index.stats", index.clone());
        assert_eq!(stats["data"]["inspect_calls"], 1);
        assert_eq!(stats["data"]["search_calls"], 2);
        assert_eq!(stats["data"]["read_calls"], 2);
        assert_eq!(stats["data"]["full_read_calls"], 1);

        assert_eq!(
            invoke("handle.close", index.clone())["data"]["closed"],
            true
        );
        assert_eq!(
            invoke("handle.close", index.clone())["data"]["closed"],
            false
        );
        assert_eq!(
            invoke("document_index.stats", index)["error"],
            "Invalid document index handle"
        );
    }

    #[test]
    fn context_retrieval_rejects_invalid_unsigned_parameters_instead_of_defaulting() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "notes", "value": "# Plan\nalpha\nbeta"}),
            &registry,
        );

        let cases = [
            ("context.read_bytes", json!({"offset": -1})),
            ("context.read_lines", json!({"start_line": -1})),
            ("context.read_formatted", json!({"end_line": 1.5})),
            ("context.search_formatted", json!({"max_matches": "10"})),
            ("context.grep", json!({"context_lines": -1})),
            (
                "context.section",
                json!({"max_depth": -1, "heading": "Plan"}),
            ),
            ("context.document.search", json!({"limit": -1})),
            ("context.document.compare", json!({"limit_each": 1.5})),
            ("context.document.read", json!({"end_line": -1})),
        ];
        for (operation, parameter) in cases {
            let mut payload = parameter;
            payload["handle"] = json!(context);
            payload["key"] = json!("notes");
            payload["query"] = json!("alpha");
            payload["pattern"] = json!("alpha");
            payload["queries"] = json!([]);
            assert!(
                dispatch(operation, &payload, &registry).unwrap().is_err(),
                "{operation} silently accepted invalid numeric input: {payload}"
            );
        }

        // Null is the portable representation of an omitted optional parameter.
        assert!(dispatch_ok(
            "context.document.read",
            json!({"handle": context, "key": "notes", "end_line": null}),
            &registry
        )["output"]
            .as_str()
            .is_some());
    }

    #[test]
    fn context_blackboard_primitives_are_available_through_the_shared_ffi() {
        let registry = UniversalHandleRegistry::default();
        let context = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "notes", "value": "# Plan\nalpha\nbeta\n"}),
            &registry,
        );
        let revision = dispatch_ok(
            "context.append",
            json!({"handle": context, "key": "notes", "content": "gamma", "expected_rev": 1}),
            &registry,
        )["revision"]
            .clone();
        assert_eq!(revision, 2);
        assert!(dispatch_ok(
            "context.read_lines",
            json!({"handle": context, "key": "notes", "start_line": 2, "end_line": 2}),
            &registry
        )["slice"]["content"]
            .as_str()
            .unwrap()
            .contains("beta"));
        assert!(dispatch_ok(
            "context.read_formatted",
            json!({"handle": context, "key": "notes", "start_line": 2, "end_line": 2}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("2 | alpha"));
        assert!(dispatch_ok(
            "context.search_formatted",
            json!({"handle": context, "key": "notes", "query": "beta", "use_regex": true}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("Match at line 3:"));
        assert!(dispatch_ok(
            "context.list_formatted",
            json!({"handle": context}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("- notes: 4 lines"));
        assert_eq!(
            dispatch_ok(
                "context.grep",
                json!({"handle": context, "key": "notes", "pattern": "gamma"}),
                &registry
            )["matches"][0]["line_text"],
            "gamma"
        );
        assert!(dispatch_ok(
            "context.sections",
            json!({"handle": context, "key": "notes"}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("Plan"));
        assert!(dispatch_ok(
            "context.section",
            json!({"handle": context, "key": "notes", "heading": "Plan"}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("alpha"));

        dispatch_ok(
            "context.set",
            json!({"handle": context, "key": "config", "value": {"service": {"name": "ledger"}}}),
            &registry,
        );
        assert!(dispatch_ok(
            "context.project",
            json!({"handle": context, "key": "config", "path": "service.name"}),
            &registry
        )["output"]
            .as_str()
            .unwrap()
            .contains("ledger"));
        dispatch_ok(
            "context.patch",
            json!({"handle": context, "key": "config", "path": "service.name", "content": "catalog", "expected_rev": 1}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "context.get",
                json!({"handle": context, "key": "config"}),
                &registry
            )["entry"]["value"]["service"]["name"],
            "catalog"
        );
    }

    #[test]
    fn context_storage_directory_and_files_are_shared_and_rooted() {
        let registry = UniversalHandleRegistry::default();
        let temporary = tempfile::tempdir().unwrap();
        let requested_root = temporary.path().join("artifacts");
        let storage_dir = dispatch_ok(
            "context.storage.create",
            json!({"storage_dir": requested_root}),
            &registry,
        )["path"]
            .as_str()
            .unwrap()
            .to_string();
        let written = dispatch_ok(
            "context.file.write",
            json!({"storage_dir": storage_dir, "filename": "nested/result.txt", "content": "complete"}),
            &registry,
        );
        let written_path = written["path"].as_str().unwrap();
        assert!(
            std::path::Path::new(written_path).ends_with(std::path::Path::new("nested/result.txt"))
        );
        assert_eq!(
            dispatch_ok(
                "context.file.read",
                json!({"storage_dir": storage_dir, "filename": "nested/result.txt"}),
                &registry
            )["content"],
            "complete"
        );
        assert!(dispatch(
            "context.file.read",
            &json!({"storage_dir": storage_dir, "filename": "../outside.txt"}),
            &registry
        )
        .unwrap()
        .is_err());
    }

    #[test]
    fn context_handle_storage_dir_backs_storage_operations_and_explicit_dir_wins() {
        let registry = UniversalHandleRegistry::default();
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("bound");
        let other = temporary.path().join("other");
        let storage_dir = dispatch_ok(
            "context.storage.create",
            json!({"storage_dir": root}),
            &registry,
        )["path"]
            .as_str()
            .unwrap()
            .to_string();
        let created = dispatch_ok(
            "context.create",
            json!({"storage_dir": storage_dir}),
            &registry,
        );
        // The response reports the resolved directory the handle is bound to.
        assert_eq!(created["storage_dir"], json!(storage_dir));
        let handle = created["handle"].as_str().unwrap().to_string();
        let unbound_created = dispatch_ok("context.create", json!({}), &registry);
        assert!(unbound_created.get("storage_dir").is_none());
        let unbound = unbound_created["handle"].as_str().unwrap().to_string();

        // No storage_dir in the request: the handle's directory is used.
        dispatch_ok(
            "context.file.write",
            json!({"handle": handle, "filename": "a/result.txt", "content": "bound"}),
            &registry,
        );
        assert_eq!(
            dispatch_ok(
                "context.file.read",
                json!({"handle": handle, "filename": "a/result.txt"}),
                &registry
            )["content"],
            "bound"
        );
        assert!(std::path::Path::new(&storage_dir)
            .join("a/result.txt")
            .exists());
        let checked = dispatch_ok(
            "context.check_storage_path",
            json!({"handle": handle, "filename": "a/result.txt"}),
            &registry,
        );
        assert!(checked["path"].as_str().unwrap().ends_with("result.txt"));
        assert!(dispatch(
            "context.file.read",
            &json!({"handle": handle, "filename": "../outside.txt"}),
            &registry
        )
        .unwrap()
        .is_err());

        // The agent tools and the prompt see the directory, too.
        let tools = dispatch_ok("context.agent_tools", json!({"handle": handle}), &registry);
        let names: Vec<&str> = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"write_artifact"), "{names:?}");
        let write_tool = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "write_artifact")
            .unwrap();
        assert_eq!(
            write_tool["base_payload"]["storage_dir"],
            json!(storage_dir)
        );
        let unbound_tools =
            dispatch_ok("context.agent_tools", json!({"handle": unbound}), &registry);
        assert!(!unbound_tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "write_artifact"));
        let prompt = dispatch_ok("context.prompt", json!({"handle": handle}), &registry);
        assert!(
            prompt["prompt"]
                .as_str()
                .unwrap()
                .contains("[Context Files:"),
            "{prompt}"
        );
        let unbound_prompt = dispatch_ok("context.prompt", json!({"handle": unbound}), &registry);
        assert!(!unbound_prompt["prompt"]
            .as_str()
            .unwrap()
            .contains("[Context Files:"));

        // An explicit storage_dir overrides the handle's (existing callers keep working).
        let other_dir = dispatch_ok(
            "context.storage.create",
            json!({"storage_dir": other}),
            &registry,
        )["path"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "context.file.write",
            json!({"handle": handle, "storage_dir": other_dir, "filename": "x.txt", "content": "explicit"}),
            &registry,
        );
        assert!(std::path::Path::new(&other_dir).join("x.txt").exists());
        assert!(!std::path::Path::new(&storage_dir).join("x.txt").exists());

        // A handle without a directory has none to resolve: Rust's existing empty-root error.
        let none = dispatch(
            "context.file.write",
            &json!({"handle": unbound, "filename": "x.txt", "content": "y"}),
            &registry,
        )
        .unwrap();
        assert!(none.is_err(), "{none:?}");

        // Bad types are rejected, and closing the handle forgets its directory.
        assert_eq!(
            dispatch("context.create", &json!({"storage_dir": 7}), &registry)
                .unwrap()
                .unwrap_err(),
            "storage_dir must be a string"
        );
        assert!(registry.context_storage_dirs.contains_key(&handle));
        crate::ffi::handles::close_registered_handle(&registry, &handle).unwrap();
        assert!(!registry.context_storage_dirs.contains_key(&handle));
    }

    #[test]
    fn rust_generates_context_tool_catalog_and_dispatches_shared_actions() {
        let registry = UniversalHandleRegistry::default();
        let handle = dispatch_ok("context.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        let catalog = dispatch_ok(
            "context.agent_tools",
            json!({"handle":handle,"agent_name":"reviewer"}),
            &registry,
        );
        assert_eq!(catalog["tools"].as_array().unwrap().len(), 6);
        assert_eq!(
            catalog["tools"][0]["operation"],
            "context.blackboard.action"
        );
        assert_eq!(
            catalog["tools"][0]["base_payload"]["agent_name"],
            "reviewer"
        );
        let keyed_catalog = dispatch_ok(
            "context.agent_tools",
            json!({"handle":handle,"agent_name":"reviewer","default_key":"document"}),
            &registry,
        );
        assert_eq!(
            keyed_catalog["tools"][0]["base_payload"]["default_key"],
            "document"
        );
        let progressive_catalog = dispatch_ok(
            "context.agent_tools",
            json!({"handle":handle,"agent_name":"reviewer","blackboard_only":true}),
            &registry,
        );
        assert_eq!(progressive_catalog["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            progressive_catalog["tools"][0]["base_payload"]["default_key"],
            "longbench_document"
        );
        assert_eq!(catalog["tools"][1]["operation"], "context.tool_action");
        assert_eq!(
            dispatch_ok(
                "context.blackboard.action",
                json!({"handle":handle,"agent_name":"reviewer","action":"write","key":"status","content":"ready"}),
                &registry
            )["output"],
            "Successfully wrote key 'status' [rev 1]."
        );
        assert_eq!(
            dispatch_ok(
                "context.tool_action",
                json!({"handle":handle,"agent_name":"reviewer","tool":"read_context","key":"status"}),
                &registry
            )["output"],
            "ready"
        );
        assert_eq!(
            dispatch_ok(
                "context.blackboard.action",
                json!({"handle":handle,"agent_name":"reviewer","default_key":"document","action":"write","content":"shared default"}),
                &registry
            )["output"],
            "Successfully wrote key 'document' [rev 1]."
        );
    }

    #[test]
    fn agents_md_and_skill_markdown_dispatch_remain_available() {
        let registry = UniversalHandleRegistry::default();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("AGENTS.md").to_string_lossy().into_owned();
        let handle = dispatch_ok("agents_md.create", json!({"path": path}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_string();
        dispatch_ok(
            "agents_md.append",
            json!({"handle": handle, "content": "Prefer small patches."}),
            &registry,
        );
        assert!(
            dispatch_ok("agents_md.load", json!({"handle": handle}), &registry)["content"]
                .as_str()
                .unwrap()
                .contains("Prefer small patches.")
        );

        let parsed = dispatch_ok(
            "skills.parse_markdown",
            json!({"content": "---\nname: release\n---\nCheck the build."}),
            &registry,
        );
        assert_eq!(parsed["frontmatter"]["name"], "release");
        assert_eq!(parsed["body"], "Check the build.");
    }

    #[test]
    fn context_create_creates_and_canonicalises_its_storage_dir() {
        let registry = UniversalHandleRegistry::default();
        let root = std::env::temp_dir().join(format!("ish-ctx-create-{}", uuid::Uuid::new_v4()));
        let requested = root.join("nested").join("..").join("store");
        let handle = dispatch_ok(
            "context.create",
            json!({"storage_dir": requested.to_string_lossy()}),
            &registry,
        )["handle"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(root.join("store").is_dir());
        dispatch_ok(
            "context.file.write",
            json!({"handle": handle, "filename": "x.txt", "content": "ok"}),
            &registry,
        );
        assert_eq!(
            std::fs::read_to_string(root.join("store").join("x.txt")).unwrap(),
            "ok"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_offloader_rejects_negative_and_fractional_limits() {
        let registry = UniversalHandleRegistry::default();
        for (field, value) in [
            ("max_bytes", json!(-1)),
            ("max_bytes", json!(1.5)),
            ("preview_chars", json!(-1)),
            ("preview_chars", json!(1.5)),
        ] {
            let error = dispatch(
                "context.offload_output",
                &json!({"output": "payload", field: value}),
                &registry,
            )
            .expect("context offloader operation should be handled")
            .expect_err("invalid numeric limits must be rejected");
            assert!(error.contains(&format!("{field} must be a non-negative integer")));
        }
        for invalid_output in [Value::Null, json!(3)] {
            let error = dispatch(
                "context.offload_output",
                &json!({"output": invalid_output}),
                &registry,
            )
            .expect("context offloader operation should be handled")
            .expect_err("non-string output must be rejected");
            assert_eq!(error, "output must be a string");
        }
    }
}

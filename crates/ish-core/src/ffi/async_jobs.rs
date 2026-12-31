use super::{handles::UniversalHandleRegistry, next_handle};
use crate::protocols::{AsyncJobStore, AsyncJobStoreError};
use serde_json::{json, Value};

fn unix_time_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

fn optional_lease_seconds(args: &Value) -> Result<f64, String> {
    match args.get("lease_seconds") {
        None => Ok(ish_data_plane::DEFAULT_LEASE_SECONDS),
        Some(value) => value
            .as_f64()
            .ok_or_else(|| crate::ffi::invalid_type("lease_seconds must be a JSON number")),
    }
}

/// The text member `name` a caller wrote; `None` when it is absent or null. Anything else is refused.
pub(super) fn member_text<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(crate::ffi::refused_member(format!(
            "{name} must be a string"
        ))),
    }
}

/// The refusal of a job store operation: what the caller gave wrongly is `invalid_argument`; the state of a job or of
/// its lease, and the database, keep their text.
fn job_refusal(error: AsyncJobStoreError) -> String {
    match error {
        AsyncJobStoreError::InvalidName(_)
        | AsyncJobStoreError::InvalidPath(_)
        | AsyncJobStoreError::UnknownJob(_)
        | AsyncJobStoreError::InvalidOutcome(_)
        | AsyncJobStoreError::InvalidLease(_) => crate::ffi::invalid_argument(error),
        _ => error.to_string(),
    }
}

pub(super) fn dispatch(
    op: &str,
    args: &Value,
    reg: &UniversalHandleRegistry,
) -> Option<Result<Value, String>> {
    if !matches!(
        op,
        "async_jobs.create"
            | "async_job.tool_definitions"
            | "async_job.format"
            | "async_jobs.launch"
            | "async_jobs.get"
            | "async_jobs.list"
            | "async_jobs.update"
            | "async_jobs.complete"
            | "async_jobs.callback_result"
            | "async_jobs.fail"
            | "async_jobs.cancel"
            | "async_jobs.reconcile"
            | "async_jobs.claim"
            | "async_jobs.renew"
            | "async_jobs.release"
            | "async_jobs.complete_claimed"
            | "async_jobs.fail_claimed"
            | "async_jobs.cancel_claimed"
            | "async_jobs.update_claimed"
            | "async_jobs.tool_action"
    ) {
        return None;
    }

    Some((|| match op {
        "async_job.tool_definitions" => Ok(json!({"tools":[
            {"name":"launch_subagent","description":"Launch a subagent asynchronously in the background. Returns a job_id immediately.","parameters":{"type":"object","properties":{"subagent_name":{"type":"string"},"prompt":{"type":"string"}},"required":["subagent_name","prompt"]}},
            {"name":"check_subagent","description":"Check the execution status and output of a background subagent by job_id.","parameters":{"type":"object","properties":{"job_id":{"type":"string"}},"required":["job_id"]}},
            {"name":"update_subagent","description":"Append guidance to the durable job record. This does not inject instructions into an already running callback.","parameters":{"type":"object","properties":{"job_id":{"type":"string"},"message":{"type":"string"}},"required":["job_id","message"]}},
            {"name":"cancel_subagent","description":"Cancel a running background subagent task.","parameters":{"type":"object","properties":{"job_id":{"type":"string"}},"required":["job_id"]}},
            {"name":"list_subagents","description":"List all background subagent jobs and their statuses.","parameters":{"type":"object","properties":{}}},
            {"name":"reconcile_subagent","description":"Record an externally verified outcome for a job interrupted by process restart.","parameters":{"type":"object","properties":{"job_id":{"type":"string"},"outcome":{"type":"string","enum":["completed","failed","cancelled"]},"detail":{"type":"string"}},"required":["job_id","outcome","detail"]}}
        ]})),
        "async_job.format" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            let now = args
                .get("now")
                .and_then(Value::as_f64)
                .unwrap_or_else(unix_time_seconds);
            let elapsed = |job: &Value| {
                let end = job
                    .get("completed_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(now);
                ((end - job.get("started_at").and_then(Value::as_f64).unwrap_or(now)).max(0.0)
                    * 10.0)
                    .round()
                    / 10.0
            };
            let text = match action {
                "validate_name" | "validate_skill_name" => {
                    let name = args
                        .get("subagent_name")
                        .or_else(|| args.get("skill_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    AsyncJobStore::validate_subagent_name(name)
                        .map_err(crate::ffi::invalid_argument)?;
                    return Ok(json!({"valid": true}));
                }
                "describe" => {
                    let id = args.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let Some(job) = args.get("job").filter(|v| !v.is_null()) else {
                        return Ok(json!({"text":format!("Error: No job found with id '{id}'.")}));
                    };
                    let status = job.get("status").and_then(Value::as_str).unwrap_or("");
                    let e = elapsed(job);
                    match status {
                        "running" => format!("Job '{id}' ({}) is still RUNNING. (Elapsed: {e:.1}s)", job.get("subagent_name").and_then(Value::as_str).unwrap_or("")),
                        "completed" => format!("Job '{id}' COMPLETED in {e:.1}s.\nResult:\n{}", job.get("result").and_then(Value::as_str).unwrap_or("")),
                        "failed" => format!("Job '{id}' FAILED with error: {}", job.get("error").and_then(Value::as_str).unwrap_or("")),
                        "interrupted" => format!("Job '{id}' was INTERRUPTED before its result was recorded. Verify external effects, then use reconcile_subagent to record the outcome. Details: {}", job.get("error").and_then(Value::as_str).unwrap_or("")),
                        "cancelled" => format!("Job '{id}' is CANCELLED."),
                        other => format!("Job '{id}' has unknown status '{other}'."),
                    }
                }
                "describe_all" => {
                    let jobs = args
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if jobs.is_empty() {
                        "No subagent jobs active or recorded.".to_string()
                    } else {
                        let lines = jobs
                            .iter()
                            .map(|job| {
                                format!(
                                    "- **{}** [{}]: {} ({:.1}s)",
                                    job.get("job_id").and_then(Value::as_str).unwrap_or(""),
                                    job.get("subagent_name")
                                        .and_then(Value::as_str)
                                        .unwrap_or(""),
                                    job.get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_uppercase(),
                                    elapsed(job)
                                )
                            })
                            .collect::<Vec<_>>();
                        format!("### Subagent Jobs:\n{}", lines.join("\n"))
                    }
                }
                "launch" => format!(
                    "Subagent '{}' launched in background with job_id: '{}'.",
                    args.get("subagent_name")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    args.get("job_id").and_then(Value::as_str).unwrap_or("")
                ),
                "cancelled" => format!(
                    "Successfully cancelled job '{}'.",
                    args.get("job_id").and_then(Value::as_str).unwrap_or("")
                ),
                "updated" => format!(
                    "Successfully sent update to job '{}'.",
                    args.get("job_id").and_then(Value::as_str).unwrap_or("")
                ),
                "reconciled" => format!(
                    "Recorded verified outcome '{}' for job '{}'.",
                    args.get("outcome").and_then(Value::as_str).unwrap_or(""),
                    args.get("job_id").and_then(Value::as_str).unwrap_or("")
                ),
                "already_finished" => format!(
                    "Job '{}' already finished (status: {}).",
                    args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                    args.get("status").and_then(Value::as_str).unwrap_or("")
                ),
                "unknown_subagent" => {
                    let name = args
                        .get("subagent_name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut names = args
                        .get("available")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect::<Vec<_>>();
                    names.sort();
                    format!(
                        "Error: Unknown subagent '{name}'. Available: {}",
                        names.join(", ")
                    )
                }
                _ => {
                    return Err(crate::ffi::invalid_argument(
                        "Unknown async_job.format action",
                    ))
                }
            };
            Ok(json!({"text":text}))
        }
        "async_jobs.create" => {
            // Unset keeps Rust's default SQLite synchronous setting (FULL) for a durable store.
            let synchronous = super::overrides::sqlite_synchronous(args, "sqlite_synchronous")?;
            let id = next_handle("async_jobs");
            let store = match member_text(args, "db_path")? {
                Some(path) => AsyncJobStore::try_open_sqlite_with_synchronous(path, synchronous)
                    .map_err(job_refusal)?,
                None => AsyncJobStore::new(),
            };
            let sqlite_synchronous = store.sqlite_synchronous();
            let created = json!({
                "handle": id,
                "sqlite_synchronous": sqlite_synchronous,
                "warnings": store.warnings(),
            });
            reg.async_jobs.insert(id, store);
            Ok(created)
        }
        "async_jobs.launch" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_create(
                member_text(args, "subagent_name")?.unwrap_or(""),
                member_text(args, "prompt")?.unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.get" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(
                json!({"job": jobs.try_get(args.get("job_id").and_then(Value::as_str).unwrap_or("")).map_err(job_refusal)?}),
            )
        }
        "async_jobs.list" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"jobs": jobs.list()?}))
        }
        "async_jobs.update" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_update_prompt(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("message").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.complete" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_complete(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("result").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.callback_result" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            let job_id = args.get("job_id").and_then(Value::as_str).unwrap_or("");
            let cancelled = match args.get("cancelled") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(cancelled)) => *cancelled,
                Some(_) => {
                    let why = "cancelled must be a boolean".to_string();
                    return Err(crate::ffi::refused_member(why));
                }
            };
            let error = member_text(args, "error")?;
            let result = member_text(args, "result")?.unwrap_or("");
            let (updated, job) = jobs.record_callback_result(job_id, result, error, cancelled)?;
            let status = job
                .as_ref()
                .and_then(|value| value.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("not_found");
            Ok(json!({"updated":updated,"status":status,"job":job}))
        }
        "async_jobs.fail" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_fail(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("error").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.cancel" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(
                json!({"job": jobs.try_cancel(args.get("job_id").and_then(Value::as_str).unwrap_or("")).map_err(job_refusal)?}),
            )
        }
        "async_jobs.reconcile" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_reconcile(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("outcome").and_then(Value::as_str).unwrap_or(""),
                args.get("detail").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.claim" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_claim_next(
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                optional_lease_seconds(args)?,
            ).map_err(job_refusal)?}))
        }
        "async_jobs.renew" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_renew_claim(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token").and_then(Value::as_str).unwrap_or(""),
                optional_lease_seconds(args)?,
            ).map_err(job_refusal)?}))
        }
        "async_jobs.release" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            jobs.try_release_claim(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
            .map_err(job_refusal)?;
            Ok(json!({"released": true}))
        }
        "async_jobs.complete_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_complete_claimed(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token").and_then(Value::as_str).unwrap_or(""),
                args.get("result").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.fail_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_fail_claimed(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token").and_then(Value::as_str).unwrap_or(""),
                args.get("error").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.cancel_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_cancel_claimed(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.update_claimed" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            Ok(json!({"job": jobs.try_update_prompt_claimed(
                args.get("job_id").and_then(Value::as_str).unwrap_or(""),
                args.get("worker_id").and_then(Value::as_str).unwrap_or(""),
                args.get("claim_token").and_then(Value::as_str).unwrap_or(""),
                args.get("message").and_then(Value::as_str).unwrap_or(""),
            ).map_err(job_refusal)?}))
        }
        "async_jobs.tool_action" => {
            let handle = args.get("handle").and_then(Value::as_str).unwrap_or("");
            let jobs = reg
                .async_jobs
                .get(handle)
                .ok_or_else(|| crate::ffi::invalid_argument("Invalid async job store handle"))?;
            let tool_name = args.get("tool_name").and_then(Value::as_str).unwrap_or("");
            let arguments = args
                .get("arguments")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            {
                use super::request_walk::{readable, Kind};
                readable(
                    &arguments,
                    "arguments",
                    &[
                        ("job_id", Kind::Text),
                        ("subagent_name", Kind::Text),
                        ("prompt", Kind::Text),
                        ("message", Kind::Text),
                        ("outcome", Kind::Text),
                        ("detail", Kind::Text),
                    ],
                )?;
            }
            let format_text = |action: &str, mut payload: Value| -> Result<String, String> {
                payload["action"] = json!(action);
                let result = dispatch("async_job.format", &payload, reg)
                    .ok_or_else(|| "async_job.format operation is unavailable".to_string())??;
                result
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| "async_job.format returned no text".to_string())
            };
            let job_id = arguments
                .get("job_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            match tool_name {
                "launch_subagent" => {
                    let name = arguments
                        .get("subagent_name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let available = args
                        .get("subagents")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if !available
                        .iter()
                        .any(|candidate| candidate.as_str() == Some(name))
                    {
                        let text = format_text(
                            "unknown_subagent",
                            json!({"subagent_name":name,"available":available}),
                        )?;
                        return Ok(json!({"action":"respond","text":text}));
                    }
                    let prompt = arguments
                        .get("prompt")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let job = jobs.create(name, prompt)?;
                    let id = job.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let text = format_text("launch", json!({"subagent_name":name,"job_id":id}))?;
                    Ok(json!({"action":"launch","job":job,"text":text}))
                }
                "check_subagent" => {
                    let job = jobs.get(job_id)?;
                    let text = format_text("describe", json!({"job_id":job_id,"job":job}))?;
                    Ok(json!({"action":"respond","text":text}))
                }
                "update_subagent" => {
                    jobs.update_prompt(
                        job_id,
                        arguments
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )?;
                    let text = format_text("updated", json!({"job_id":job_id}))?;
                    Ok(json!({"action":"respond","text":text}))
                }
                "cancel_subagent" => {
                    let before = jobs.get(job_id)?;
                    let Some(existing) = before.as_ref() else {
                        let text =
                            format_text("describe", json!({"job_id":job_id,"job":Value::Null}))?;
                        return Ok(json!({"action":"respond","text":text,"cancel_callback":false}));
                    };
                    let running = existing.get("status").and_then(Value::as_str) == Some("running");
                    let job = jobs.cancel(job_id)?;
                    let status = job
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let action = if running {
                        "cancelled"
                    } else {
                        "already_finished"
                    };
                    let text = format_text(action, json!({"job_id":job_id,"status":status}))?;
                    Ok(
                        json!({"action":if running {"cancel"} else {"respond"},"cancel_callback":running,"text":text,"job":job}),
                    )
                }
                "list_subagents" => {
                    let jobs = jobs.list()?;
                    let text = format_text("describe_all", json!({"jobs":jobs}))?;
                    Ok(json!({"action":"respond","text":text}))
                }
                "reconcile_subagent" => {
                    let outcome = arguments
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    jobs.reconcile(
                        job_id,
                        outcome,
                        arguments
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )?;
                    let text =
                        format_text("reconciled", json!({"job_id":job_id,"outcome":outcome}))?;
                    Ok(json!({"action":"respond","text":text}))
                }
                _ => Err(crate::ffi::invalid_argument(format!(
                    "Unknown async delegation tool '{tool_name}'"
                ))),
            }
        }
        _ => unreachable!("operation name was checked above"),
    })())
}

#[cfg(test)]
mod tests {
    #[test]
    fn omitted_lease_uses_canonical_default_and_explicit_invalid_values_are_rejected() {
        assert_eq!(
            super::optional_lease_seconds(&serde_json::json!({})).unwrap(),
            ish_data_plane::DEFAULT_LEASE_SECONDS
        );
        assert_eq!(
            super::optional_lease_seconds(&serde_json::json!({"lease_seconds": 0})).unwrap(),
            0.0
        );
        assert!(
            super::optional_lease_seconds(&serde_json::json!({"lease_seconds": "30"})).is_err()
        );
    }

    use super::dispatch;
    use crate::ffi::handles::UniversalHandleRegistry;
    use serde_json::json;

    fn call(
        op: &str,
        payload: serde_json::Value,
        registry: &UniversalHandleRegistry,
    ) -> serde_json::Value {
        dispatch(op, &payload, registry)
            .expect("operation should be handled")
            .expect("operation should succeed")
    }

    #[test]
    fn subagent_name_validation_is_shared_with_host_registries() {
        let registry = UniversalHandleRegistry::default();
        assert!(call(
            "async_job.format",
            json!({"action":"validate_name","subagent_name":"worker"}),
            &registry,
        )["valid"]
            .as_bool()
            .unwrap());
        let error = dispatch(
            "async_job.format",
            &json!({"action":"validate_name","subagent_name":"  "}),
            &registry,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            error,
            crate::ffi::invalid_argument("subagent name must not be blank")
        );
    }

    #[test]
    fn async_job_format_defaults_now_to_rust_clock_and_keeps_explicit_override() {
        let registry = UniversalHandleRegistry::default();
        let started_at = super::unix_time_seconds() - 5.0;
        let formatted = call(
            "async_job.format",
            json!({
                "action":"describe",
                "job_id":"job-clock",
                "job":{"status":"running","subagent_name":"worker","started_at":started_at}
            }),
            &registry,
        );
        let text = formatted["text"].as_str().unwrap();
        let elapsed = text
            .split("Elapsed: ")
            .nth(1)
            .unwrap()
            .trim_end_matches("s)")
            .parse::<f64>()
            .unwrap();
        assert!(
            (4.8..6.0).contains(&elapsed),
            "unexpected Rust-clock elapsed time: {text}"
        );

        let explicit = call(
            "async_job.format",
            json!({
                "action":"describe",
                "job_id":"job-explicit-clock",
                "now":123.0,
                "job":{"status":"running","subagent_name":"worker","started_at":100.0}
            }),
            &registry,
        );
        assert!(explicit["text"]
            .as_str()
            .unwrap()
            .contains("Elapsed: 23.0s"));
    }

    #[test]
    fn callback_result_selects_one_rust_owned_terminal_transition() {
        let registry = UniversalHandleRegistry::default();
        let handle = call("async_jobs.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_owned();

        let completed_id = call(
            "async_jobs.launch",
            json!({"handle":handle,"subagent_name":"worker","prompt":"complete"}),
            &registry,
        )["job"]["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let completed = call(
            "async_jobs.callback_result",
            json!({"handle":handle,"job_id":completed_id,"result":"done"}),
            &registry,
        );
        assert_eq!(completed["updated"], true);
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["job"]["result"], "done");

        let failed_id = call(
            "async_jobs.launch",
            json!({"handle":handle,"subagent_name":"worker","prompt":"fail"}),
            &registry,
        )["job"]["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let failed = call(
            "async_jobs.callback_result",
            json!({"handle":handle,"job_id":failed_id,"error":"failed"}),
            &registry,
        );
        assert_eq!(failed["updated"], true);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["job"]["error"], "failed");

        let cancelled_id = call(
            "async_jobs.launch",
            json!({"handle":handle,"subagent_name":"worker","prompt":"cancel"}),
            &registry,
        )["job"]["job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cancelled = call(
            "async_jobs.callback_result",
            json!({"handle":handle,"job_id":cancelled_id,"cancelled":true}),
            &registry,
        );
        assert_eq!(cancelled["updated"], true);
        assert_eq!(cancelled["status"], "cancelled");

        let late_result = call(
            "async_jobs.callback_result",
            json!({"handle":handle,"job_id":cancelled_id,"result":"too late"}),
            &registry,
        );
        assert_eq!(late_result["updated"], false);
        assert_eq!(late_result["status"], "cancelled");
        assert_eq!(
            late_result["job"]["result"],
            "Job was cancelled by supervisor."
        );
    }

    #[test]
    fn tool_action_owns_fleet_routing_formatting_and_job_transitions() {
        let registry = UniversalHandleRegistry::default();
        let handle = call("async_jobs.create", json!({}), &registry)["handle"]
            .as_str()
            .unwrap()
            .to_owned();
        let launched = call(
            "async_jobs.tool_action",
            json!({
                "handle":handle,
                "tool_name":"launch_subagent",
                "subagents":["worker"],
                "arguments":{"subagent_name":"worker","prompt":"do work"}
            }),
            &registry,
        );
        assert_eq!(launched["action"], "launch");
        assert!(launched["text"]
            .as_str()
            .unwrap()
            .contains("launched in background"));
        let job_id = launched["job"]["job_id"].as_str().unwrap().to_owned();

        let unknown = call(
            "async_jobs.tool_action",
            json!({
                "handle":handle,
                "tool_name":"launch_subagent",
                "subagents":["worker"],
                "arguments":{"subagent_name":"missing","prompt":"do work"}
            }),
            &registry,
        );
        assert_eq!(unknown["action"], "respond");
        assert!(unknown["text"]
            .as_str()
            .unwrap()
            .contains("Unknown subagent 'missing'"));

        let completed = call(
            "async_jobs.callback_result",
            json!({"handle":handle,"job_id":job_id,"result":"done"}),
            &registry,
        );
        assert_eq!(completed["status"], "completed");
        let described = call(
            "async_jobs.tool_action",
            json!({"handle":handle,"tool_name":"check_subagent","arguments":{"job_id":job_id}}),
            &registry,
        );
        assert!(described["text"].as_str().unwrap().contains("COMPLETED"));
        assert!(described["text"].as_str().unwrap().contains("done"));

        let listed = call(
            "async_jobs.tool_action",
            json!({"handle":handle,"tool_name":"list_subagents","arguments":{}}),
            &registry,
        );
        assert!(listed["text"].as_str().unwrap().contains(&job_id));
    }
}

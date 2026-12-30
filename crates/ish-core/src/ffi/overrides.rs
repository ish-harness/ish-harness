//! Request-field readers for overrides of Rust defaults.
//!
//! Every SDK sends an override field only when the caller set it; an absent or `null` field means
//! "use the Rust default", which lives only at the call site in Rust. A present field is validated
//! here and a bad value is refused with the `invalid_argument` code.

use super::invalid_argument;
use serde_json::Value;

fn present<'a>(args: &'a Value, field: &str) -> Option<&'a Value> {
    args.get(field).filter(|value| !value.is_null())
}

/// An integer of at least 1, or `None` when the field is absent or null.
pub(crate) fn positive_u64(args: &Value, field: &str) -> Result<Option<u64>, String> {
    match present(args, field) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|number| *number > 0)
            .map(Some)
            .ok_or_else(|| invalid_argument(format!("{field} must be a positive integer"))),
    }
}

/// [`positive_u64`] as a `usize`.
pub(crate) fn positive_usize(args: &Value, field: &str) -> Result<Option<usize>, String> {
    positive_u64(args, field)?
        .map(|number| {
            usize::try_from(number)
                .map_err(|_| invalid_argument(format!("{field} must be a positive integer")))
        })
        .transpose()
}

/// An integer of at least 0, or `None` when the field is absent or null.
pub(crate) fn nonnegative_u64(args: &Value, field: &str) -> Result<Option<u64>, String> {
    match present(args, field) {
        None => Ok(None),
        Some(value) => super::request_walk::whole(value)
            .map(Some)
            .ok_or_else(|| invalid_argument(format!("{field} must be a non-negative integer"))),
    }
}

/// A finite number greater than 0, or `None` when the field is absent or null.
pub(crate) fn positive_f64(args: &Value, field: &str) -> Result<Option<f64>, String> {
    match present(args, field) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite() && *number > 0.0)
            .map(Some)
            .ok_or_else(|| invalid_argument(format!("{field} must be a positive finite number"))),
    }
}

/// A named choice: the caller's text when it is one of `accepted`, or `None` when the field is
/// absent or null. Any other value is refused with the accepted names, never replaced by a default.
pub(crate) fn choice<'a>(
    args: &'a Value,
    field: &str,
    accepted: &[&str],
) -> Result<Option<&'a str>, String> {
    let Some(value) = present(args, field) else {
        return Ok(None);
    };
    match value.as_str() {
        Some(text) if accepted.contains(&text) => Ok(Some(text)),
        _ => Err(invalid_argument(format!(
            "{field} must be one of {}, not {value}",
            accepted.join(", ")
        ))),
    }
}

/// [`choice`] for a field that takes any letter case and where blank text means unset; the answer
/// is lower case.
pub(crate) fn choice_any_case(
    args: &Value,
    field: &str,
    accepted: &[&str],
) -> Result<Option<String>, String> {
    let lowered = match present(args, field) {
        Some(Value::String(text)) if text.trim().is_empty() => return Ok(None),
        Some(Value::String(text)) => Value::String(text.to_lowercase()),
        Some(other) => other.clone(),
        None => return Ok(None),
    };
    let lowered = serde_json::json!({ field: lowered });
    Ok(choice(&lowered, field, accepted)?.map(str::to_owned))
}

/// A SQLite `synchronous` pragma value (`OFF`, `NORMAL`, `FULL` or `EXTRA`, any case), or `None`
/// when the field is absent or null.
pub(crate) fn sqlite_synchronous(
    args: &Value,
    field: &str,
) -> Result<Option<&'static str>, String> {
    let Some(value) = present(args, field) else {
        return Ok(None);
    };
    let text = value.as_str().unwrap_or_default().to_ascii_uppercase();
    ["OFF", "NORMAL", "FULL", "EXTRA"]
        .into_iter()
        .find(|mode| *mode == text)
        .map(Some)
        .ok_or_else(|| {
            invalid_argument(format!(
                "{field} must be one of \"OFF\", \"NORMAL\", \"FULL\" or \"EXTRA\""
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn code_of(error: String) -> String {
        let envelope = super::super::error_envelope(error);
        envelope["code"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn absent_and_null_mean_the_rust_default() {
        for args in [json!({}), json!({"n": null})] {
            assert_eq!(positive_u64(&args, "n").unwrap(), None);
            assert_eq!(nonnegative_u64(&args, "n").unwrap(), None);
            assert_eq!(positive_f64(&args, "n").unwrap(), None);
            assert_eq!(sqlite_synchronous(&args, "n").unwrap(), None);
        }
    }

    #[test]
    fn valid_values_pass_through_unchanged() {
        assert_eq!(positive_u64(&json!({"n": 7}), "n").unwrap(), Some(7));
        assert_eq!(positive_usize(&json!({"n": 7}), "n").unwrap(), Some(7));
        assert_eq!(nonnegative_u64(&json!({"n": 0}), "n").unwrap(), Some(0));
        assert_eq!(positive_f64(&json!({"n": 0.25}), "n").unwrap(), Some(0.25));
        assert_eq!(
            sqlite_synchronous(&json!({"n": "full"}), "n").unwrap(),
            Some("FULL")
        );
    }

    #[test]
    fn bad_values_are_refused_with_invalid_argument() {
        for bad in [json!(0), json!(-1), json!(1.5), json!("3"), json!(true)] {
            let error = positive_u64(&json!({"n": bad}), "n").unwrap_err();
            assert!(error.contains("n must be a positive integer"), "{error}");
            assert_eq!(code_of(error), "invalid_argument");
        }
        let error = nonnegative_u64(&json!({"n": -1}), "n").unwrap_err();
        assert_eq!(code_of(error), "invalid_argument");
        for bad in [json!(0), json!(-0.5), json!("1")] {
            let error = positive_f64(&json!({"n": bad}), "n").unwrap_err();
            assert_eq!(code_of(error), "invalid_argument");
        }
        let error = sqlite_synchronous(&json!({"n": "sometimes"}), "n").unwrap_err();
        assert_eq!(code_of(error), "invalid_argument");
    }
}

/// Each override reaches its Rust owner through the operation that carries it, and a bad value is
/// refused with `invalid_argument`.
#[cfg(test)]
mod operation_tests {
    use super::super::ish_invoke_json;
    use serde_json::{json, Value};

    fn invoke(op: &str, args: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &args.to_string()))
            .expect("FFI returns a JSON envelope")
    }

    fn close(handle: &Value) {
        let _ = invoke("handle.close", json!({"handle": handle}));
    }

    fn refused(op: &str, args: Value) {
        let out = invoke(op, args.clone());
        assert_eq!(out["ok"], false, "{op} {args} -> {out}");
        assert_eq!(out["code"], "invalid_argument", "{op} {args} -> {out}");
    }

    #[test]
    fn sandbox_create_sets_the_command_defaults_of_its_tools() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let default = invoke("sandbox.create", json!({"root_dir": root}));
        assert_eq!(default["data"]["default_timeout"], 30.0, "{default}");
        assert_eq!(default["data"]["max_cpu_seconds"], Value::Null);
        assert_eq!(default["data"]["max_memory_bytes"], Value::Null);
        close(&default["data"]["handle"]);

        let set = invoke(
            "sandbox.create",
            json!({"root_dir": root, "default_timeout": 0.2, "max_cpu_seconds": 7, "max_memory_bytes": 0}),
        );
        assert_eq!(set["data"]["default_timeout"], 0.2, "{set}");
        assert_eq!(set["data"]["max_cpu_seconds"], 7);
        assert_eq!(set["data"]["max_memory_bytes"], Value::Null);
        #[cfg(unix)]
        {
            let out = invoke(
                "sandbox.execute",
                json!({"handle": set["data"]["handle"], "command": "sleep 3"}),
            );
            assert_eq!(
                out["data"]["output"], "Error: Command timed out after 0.2 seconds.",
                "{out}"
            );
        }
        close(&set["data"]["handle"]);
        for (field, bad) in [
            ("default_timeout", json!(0)),
            ("default_timeout", json!(-1.0)),
            ("max_cpu_seconds", json!(-1)),
            ("max_memory_bytes", json!("1")),
        ] {
            refused("sandbox.create", json!({"root_dir": root, field: bad}));
        }
    }

    /// Opening a store answers what could not be done to keep its files private: here the database is a
    /// link, whose target ish leaves as it is.
    #[test]
    fn a_store_that_is_not_private_says_so_in_its_open_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        for (operation, member) in [
            ("persistence.create", "path"),
            ("persistence.resolve", "path"),
            ("events.mailbox.create", "path"),
            ("async_jobs.create", "db_path"),
        ] {
            let private = invoke(operation, json!({member: path("private.db")}));
            assert_eq!(private["data"]["warnings"], json!([]), "{private}");
            close(&private["data"]["handle"]);
            let in_memory = invoke(operation, json!({}));
            assert_eq!(in_memory["data"]["warnings"], json!([]), "{in_memory}");
            close(&in_memory["data"]["handle"]);
            #[cfg(unix)]
            {
                let target = dir.path().join(format!("{operation}.target"));
                std::fs::write(&target, b"").unwrap();
                let link = path(&format!("{operation}.link"));
                std::os::unix::fs::symlink(&target, &link).unwrap();
                let linked = invoke(operation, json!({member: link}));
                let warnings = linked["data"]["warnings"].as_array().unwrap();
                assert_eq!(warnings.len(), 1, "{linked}");
                assert_eq!(warnings[0]["code"], "store_not_private");
                assert!(
                    warnings[0]["message"]
                        .as_str()
                        .unwrap()
                        .contains("not a regular file"),
                    "{linked}"
                );
                if operation == "persistence.create" {
                    let reused = invoke(
                        "persistence.resolve",
                        json!({"handle": linked["data"]["handle"]}),
                    );
                    assert_eq!(reused["data"]["warnings"], linked["data"]["warnings"]);
                }
                close(&linked["data"]["handle"]);
            }
        }
    }

    #[test]
    fn sqlite_settings_reach_the_persistence_job_and_mailbox_stores() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir
            .path()
            .join("wal.sqlite3")
            .to_string_lossy()
            .into_owned();
        let default = invoke("persistence.create", json!({"path": wal}));
        assert_eq!(default["data"]["sqlite_synchronous"], "NORMAL", "{default}");
        assert_eq!(default["data"]["sqlite_busy_timeout_ms"], 5000);
        close(&default["data"]["handle"]);
        let wal2 = dir
            .path()
            .join("wal2.sqlite3")
            .to_string_lossy()
            .into_owned();
        let set = invoke(
            "persistence.create",
            json!({"path": wal2, "sqlite_synchronous": "full", "sqlite_busy_timeout_ms": 250}),
        );
        assert_eq!(set["data"]["sqlite_synchronous"], "FULL", "{set}");
        assert_eq!(set["data"]["sqlite_busy_timeout_ms"], 250);
        close(&set["data"]["handle"]);
        let memory = invoke("persistence.create", json!({"mode": "memory"}));
        assert_eq!(
            memory["data"]["sqlite_synchronous"],
            Value::Null,
            "{memory}"
        );
        close(&memory["data"]["handle"]);
        refused(
            "persistence.create",
            json!({"path": wal, "sqlite_synchronous": "SOMETIMES"}),
        );
        refused(
            "persistence.create",
            json!({"path": wal, "sqlite_busy_timeout_ms": -5}),
        );

        let jobs_path = dir
            .path()
            .join("jobs.sqlite3")
            .to_string_lossy()
            .into_owned();
        let jobs = invoke("async_jobs.create", json!({"db_path": jobs_path}));
        assert_eq!(jobs["data"]["sqlite_synchronous"], "FULL", "{jobs}");
        close(&jobs["data"]["handle"]);
        let jobs_path2 = dir
            .path()
            .join("jobs2.sqlite3")
            .to_string_lossy()
            .into_owned();
        let jobs = invoke(
            "async_jobs.create",
            json!({"db_path": jobs_path2, "sqlite_synchronous": "NORMAL"}),
        );
        assert_eq!(jobs["data"]["sqlite_synchronous"], "NORMAL", "{jobs}");
        close(&jobs["data"]["handle"]);
        let in_memory = invoke("async_jobs.create", json!({}));
        assert_eq!(in_memory["data"]["sqlite_synchronous"], Value::Null);
        close(&in_memory["data"]["handle"]);
        refused("async_jobs.create", json!({"sqlite_synchronous": 1}));

        let mailbox_path = dir
            .path()
            .join("mailbox.sqlite3")
            .to_string_lossy()
            .into_owned();
        let mailbox = invoke("events.mailbox.create", json!({"path": mailbox_path}));
        assert_eq!(mailbox["data"]["sqlite_synchronous"], "FULL", "{mailbox}");
        close(&mailbox["data"]["handle"]);
        let mailbox_path2 = dir
            .path()
            .join("mailbox2.sqlite3")
            .to_string_lossy()
            .into_owned();
        let mailbox = invoke(
            "events.mailbox.create",
            json!({"path": mailbox_path2, "sqlite_synchronous": "off"}),
        );
        assert_eq!(mailbox["data"]["sqlite_synchronous"], "OFF", "{mailbox}");
        close(&mailbox["data"]["handle"]);
        refused(
            "events.mailbox.create",
            json!({"path": mailbox_path, "sqlite_synchronous": "slow"}),
        );
    }

    #[test]
    fn object_table_capacity_is_set_at_create() {
        let default = invoke("data.object.create", json!({}));
        assert_eq!(default["data"]["capacity_bytes"], 64 * 1024 * 1024);
        close(&default["data"]["handle"]);
        let small = invoke("data.object.create", json!({"capacity_bytes": 4}));
        assert_eq!(small["data"]["capacity_bytes"], 4);
        let handle = small["data"]["handle"].clone();
        let first = invoke(
            "data.object.store",
            json!({"handle": handle, "data": "AQID"}),
        );
        let second = invoke(
            "data.object.store",
            json!({"handle": handle, "data": "BAUG"}),
        );
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(second["ok"], true, "{second}");
        let len = invoke("data.object.len", json!({"handle": handle}));
        assert_eq!(len["data"]["count"], 1, "{len}");
        close(&handle);
        refused("data.object.create", json!({"capacity_bytes": -1}));
    }

    #[test]
    fn event_bus_subscription_buffer_and_poll_wait_are_overridable() {
        let default = invoke("events.create", json!({}));
        assert_eq!(default["data"]["subscription_buffer"], 1024);
        assert_eq!(default["data"]["diagnostic_capacity"], 128);
        close(&default["data"]["handle"]);
        let bus = invoke("events.create", json!({"subscription_buffer": 2}));
        assert_eq!(bus["data"]["subscription_buffer"], 2);
        let handle = bus["data"]["handle"].clone();
        let sub = invoke(
            "events.subscribe",
            json!({"handle": handle, "pattern": "*"}),
        );
        let subscription = sub["data"]["subscription"].clone();
        for index in 0..5 {
            invoke(
                "events.publish",
                json!({"handle": handle, "topic": "t", "payload": index}),
            );
        }
        let polled = invoke(
            "events.poll",
            json!({"subscription": subscription, "wait_ms": 0}),
        );
        assert_eq!(
            polled["data"]["messages"].as_array().unwrap().len(),
            2,
            "{polled}"
        );
        assert_eq!(polled["data"]["lagged"], 3, "{polled}");
        refused(
            "events.poll",
            json!({"subscription": subscription, "wait_ms": -1}),
        );
        close(&handle);
        refused("events.create", json!({"subscription_buffer": 0}));
    }

    #[test]
    fn document_tool_output_caps_are_set_at_create() {
        let source = (1..=40)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let index = invoke(
            "document_index.create",
            json!({"source": source, "max_read_lines": 3}),
        );
        assert_eq!(index["data"]["max_read_lines"], 3, "{index}");
        assert_eq!(index["data"]["max_output_chars"], 9000);
        let read = invoke(
            "document_index.read",
            json!({"handle": index["data"]["handle"], "start_line": 1}),
        );
        let output = read["data"]["output"].as_str().unwrap_or_default();
        assert!(output.starts_with("lines=1-3 of 40"), "{read}");
        close(&index["data"]["handle"]);
        refused(
            "document_index.create",
            json!({"source": "x", "max_read_lines": 0}),
        );

        let context = invoke("context.create", json!({"document_max_output_chars": 50}));
        assert_eq!(
            context["data"]["document_max_output_chars"], 50,
            "{context}"
        );
        assert_eq!(context["data"]["document_max_read_lines"], 80);
        assert_eq!(context["data"]["document_full_read_chars"], 12000);
        let handle = context["data"]["handle"].clone();
        invoke(
            "context.set",
            json!({"handle": handle, "key": "doc", "value": source}),
        );
        let read = invoke(
            "context.document.read",
            json!({"handle": handle, "key": "doc", "start_line": 1, "end_line": 40}),
        );
        let output = read["data"]["output"].as_str().unwrap_or_default();
        assert!(output.chars().count() <= 80, "{read}");
        close(&handle);
        refused("context.create", json!({"document_max_output_chars": 0}));
    }

    #[test]
    fn mcp_catalog_limits_are_overridable() {
        let refused_continue = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor": "c", "seen_cursors": [], "pages_returned": 2, "max_catalog_pages": 2}),
        );
        assert_eq!(refused_continue["ok"], false, "{refused_continue}");
        assert_eq!(
            refused_continue["code"], "catalog_page_limit",
            "{refused_continue}"
        );
        let repeated = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor": "c", "seen_cursors": ["c"], "pages_returned": 1}),
        );
        assert_eq!(repeated["code"], "catalog_cursor_repeated", "{repeated}");
        assert!(refused_continue["error"]
            .as_str()
            .unwrap()
            .contains("2-page limit"));
        let default = invoke(
            "mcp.client.catalog_continue",
            json!({"next_cursor": "c", "seen_cursors": [], "pages_returned": 2}),
        );
        assert_eq!(default["data"]["continue"], true, "{default}");
        refused(
            "mcp.client.catalog_continue",
            json!({"next_cursor": "c", "seen_cursors": [], "pages_returned": 2, "max_catalog_pages": 0}),
        );

        let tools = (0..3)
            .map(|index| json!({"name": format!("t{index}"), "inputSchema": {"type": "object"}}))
            .collect::<Vec<_>>();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
        let paged = invoke(
            "mcp.server.dispatch",
            json!({"request": request, "tools": tools, "catalog_page_size": 2}),
        );
        let result = &paged["data"]["response"]["result"];
        assert_eq!(result["tools"].as_array().unwrap().len(), 2, "{paged}");
        assert!(result["nextCursor"].is_string(), "{paged}");
        let whole = invoke(
            "mcp.server.dispatch",
            json!({"request": request, "tools": tools}),
        );
        assert_eq!(
            whole["data"]["response"]["result"]["tools"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        refused(
            "mcp.server.dispatch",
            json!({"request": request, "tools": tools, "catalog_page_size": 0}),
        );
    }

    #[test]
    fn reconcile_resume_requires_its_arguments_and_a_known_resolution() {
        let created = invoke("persistence.create", json!({"mode": "memory"}));
        let handle = created["data"]["handle"].clone();
        let base = json!({"handle": handle, "snapshot_id": "s1", "resolution": "retry", "process_stopped": true});
        let ok = invoke("persistence.snapshot.reconcile_resume", base.clone());
        assert_eq!(ok["data"]["reconciled"], false, "{ok}");
        for field in ["snapshot_id", "resolution", "process_stopped"] {
            let mut args = base.clone();
            args.as_object_mut().unwrap().remove(field);
            refused("persistence.snapshot.reconcile_resume", args);
        }
        let mut bogus = base.clone();
        bogus["resolution"] = json!("bogus");
        refused("persistence.snapshot.reconcile_resume", bogus);
        let mut wrong_type = base.clone();
        wrong_type["process_stopped"] = json!("yes");
        let out = invoke("persistence.snapshot.reconcile_resume", wrong_type);
        assert_eq!(out["code"], "invalid_type", "{out}");
        close(&handle);
    }

    #[test]
    fn helper_operations_code_a_missing_argument() {
        refused("otel.hex", json!({}));
        refused("agent.options.validate", json!({}));
        refused("tool.operation.request", json!({}));
    }

    #[test]
    fn agent_and_model_overrides_are_validated() {
        let error =
            super::super::validate_shared_agent_options(&json!({"circuit_breaker_threshold": 0}))
                .unwrap_err();
        assert!(error.starts_with("ISH_INVALID_ARGUMENT:"), "{error}");
        for (field, bad) in [
            ("connect_timeout", json!(0)),
            ("retry_backoff_base", json!(-1)),
            ("retry_backoff_max", json!("1")),
            ("sse_max_line_bytes", json!(0)),
        ] {
            refused(
                "model.provider.normalize",
                json!({"provider": "openai_chat", "model": "gpt-4o-mini", field: bad}),
            );
        }
        let ok = invoke(
            "model.provider.normalize",
            json!({"provider": "openai_chat", "model": "gpt-4o-mini", "connect_timeout": 2.5,
                   "retry_backoff_base": 0.1, "retry_backoff_max": 1.0, "sse_max_line_bytes": 4096}),
        );
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["data"]["connect_timeout"], 2.5, "{ok}");
        assert_eq!(ok["data"]["sse_max_line_bytes"], 4096, "{ok}");
    }
}

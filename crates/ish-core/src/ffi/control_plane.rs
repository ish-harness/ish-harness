//! `control_plane.*` operations: run the `ish-server` control plane (HTTP/SSE API, SQLite control
//! state, audit chain) inside the host process on Rust-owned threads. Built without the `server`
//! feature the operations stay in the manifest and fail with the stable code `feature_disabled`.

use serde_json::Value;

/// Default time `control_plane.stop` lets open connections finish.
#[cfg(feature = "server")]
const DEFAULT_STOP_TIMEOUT_MS: u64 = 5_000;
/// Upper bound for `control_plane.stop`'s `timeout_ms`.
#[cfg(feature = "server")]
const MAX_STOP_TIMEOUT_MS: u64 = 600_000;

/// Prefix of a control plane handle (`control_plane.start`).
pub(super) const HANDLE_PREFIX: &str = "cp_";

/// `handle.close` of a control plane handle: stop the server like `control_plane.stop` with its default
/// timeout. False when the handle is unknown or already stopped (and without the `server` feature).
#[cfg(feature = "server")]
pub(super) fn close_handle(handle: &str) -> bool {
    enabled::stop_handle(handle, DEFAULT_STOP_TIMEOUT_MS).is_some()
}

/// Takes the running control plane `handle` out of the table; the result stops it.
#[cfg(feature = "server")]
pub(super) fn detach_handle(handle: &str) -> Option<Box<dyn FnOnce() + Send>> {
    enabled::detach(handle, DEFAULT_STOP_TIMEOUT_MS)
}

#[cfg(not(feature = "server"))]
pub(super) fn detach_handle(_handle: &str) -> Option<Box<dyn FnOnce() + Send>> {
    None
}

#[cfg(not(feature = "server"))]
pub(super) fn close_handle(_handle: &str) -> bool {
    false
}

pub(super) fn dispatch(op: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match op {
        "control_plane.start" => start(args),
        "control_plane.status" => status(args),
        "control_plane.stop" => stop(args),
        _ => return None,
    })
}

#[cfg(not(feature = "server"))]
fn disabled() -> Result<Value, String> {
    Err(super::coded_error(
        "feature_disabled",
        "ish-core was built without the `server` feature; control_plane operations are unavailable",
    ))
}

#[cfg(not(feature = "server"))]
fn start(_args: &Value) -> Result<Value, String> {
    disabled()
}

#[cfg(not(feature = "server"))]
fn status(_args: &Value) -> Result<Value, String> {
    disabled()
}

#[cfg(not(feature = "server"))]
fn stop(_args: &Value) -> Result<Value, String> {
    disabled()
}

#[cfg(feature = "server")]
use enabled::{start, status, stop};

#[cfg(feature = "server")]
mod enabled {
    use super::{DEFAULT_STOP_TIMEOUT_MS, MAX_STOP_TIMEOUT_MS};
    use crate::ffi::invalid_argument;
    use dashmap::DashMap;
    use ish_server::{
        ControlPlaneConfig, ControlPlaneError, ControlPlaneSettings, CoreHost, ServerHandle,
    };
    use parking_lot::Mutex;
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    /// The control plane calls back into this library's own ABI dispatcher.
    struct AbiCoreHost;

    impl CoreHost for AbiCoreHost {
        fn invoke(&self, operation: &str, request: &[u8]) -> Result<Vec<u8>, ControlPlaneError> {
            let request = std::str::from_utf8(request)
                .map_err(|_| ControlPlaneError::Core("request is not UTF-8".into()))?;
            Ok(crate::ffi::ish_invoke_json(operation, request).into_bytes())
        }

        fn abi_version(&self) -> u32 {
            crate::ffi::ish_ffi_abi_version()
        }
    }

    fn servers() -> &'static DashMap<String, Arc<Mutex<ServerHandle>>> {
        static SERVERS: OnceLock<DashMap<String, Arc<Mutex<ServerHandle>>>> = OnceLock::new();
        SERVERS.get_or_init(DashMap::new)
    }

    fn optional_string<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.as_str())),
            Some(_) => Err(invalid_argument(format!("{key} must be a string"))),
        }
    }

    fn under(base: &Path, path: &str) -> PathBuf {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            base.join(path)
        }
    }

    fn handle_of(args: &Value) -> Result<&str, String> {
        args.get("handle")
            .and_then(Value::as_str)
            .filter(|handle| !handle.is_empty())
            .ok_or_else(|| invalid_argument("handle must be a non-empty string"))
    }

    fn describe(handle: &str, server: &ServerHandle) -> Value {
        let address = server.local_addr();
        json!({
            "handle": handle,
            "host": address.ip().to_string(),
            "port": address.port(),
            "address": address.to_string(),
            "url": server.url(),
        })
    }

    fn optional_limit(args: &Value, key: &str) -> Result<Option<usize>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .filter(|limit| *limit > 0)
                .and_then(|limit| usize::try_from(limit).ok())
                .map(Some)
                .ok_or_else(|| invalid_argument(format!("{key} must be a positive integer"))),
        }
    }

    /// The request's CORS, rate-limit, blob-directory and provider-key settings; each unset field
    /// falls back to its environment variable inside ish-server (`ControlPlaneSettings`).
    fn settings(args: &Value, workspace: &Path) -> Result<ControlPlaneSettings, String> {
        let rate_limit_enabled = match args.get("rate_limit_enabled") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(enabled)) => Some(*enabled),
            Some(_) => return Err(invalid_argument("rate_limit_enabled must be a boolean")),
        };
        let provider_api_keys = match args.get("provider_api_keys") {
            None | Some(Value::Null) => Default::default(),
            Some(Value::Object(keys)) => keys
                .iter()
                .map(|(provider, key)| match key {
                    Value::String(key) => Ok((provider.clone(), key.clone())),
                    _ => Err(invalid_argument(format!(
                        "provider_api_keys.{provider} must be a string"
                    ))),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(invalid_argument("provider_api_keys must be an object")),
        };
        Ok(ControlPlaneSettings {
            cors_origin: optional_string(args, "cors_origin")?.map(str::to_owned),
            rate_limit_enabled,
            default_rate_limit: optional_limit(args, "default_rate_limit")?,
            decisions_rate_limit: optional_limit(args, "decisions_rate_limit")?,
            blob_dir: optional_string(args, "blob_dir")?.map(|path| under(workspace, path)),
            provider_api_keys,
            max_body_bytes: optional_limit(args, "max_body_bytes")?,
        })
    }

    pub(super) fn start(args: &Value) -> Result<Value, String> {
        let host = optional_string(args, "host")?.unwrap_or("127.0.0.1");
        if host.trim().is_empty() {
            return Err(invalid_argument("host must not be empty"));
        }
        let port = match args.get("port") {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .ok_or_else(|| invalid_argument("port must be an integer in 0..=65535"))?,
        };
        let workspace = match optional_string(args, "workspace")? {
            Some(path) => PathBuf::from(path),
            None => std::env::current_dir()
                .map_err(|error| format!("Could not read the current directory: {error}"))?,
        };
        let workspace = dunce::canonicalize(&workspace).map_err(|error| {
            invalid_argument(format!(
                "workspace '{}' is not readable: {error}",
                workspace.display()
            ))
        })?;
        let database_path = under(
            &workspace,
            optional_string(args, "database_path")?.unwrap_or("ish-control-plane.sqlite3"),
        );
        let ui_dir = optional_string(args, "ui_dir")?.map(|path| under(&workspace, path));
        // An explicit key wins, then ISH_ADMIN_API_KEY; with neither, generate a random
        // key (two v4 UUIDs: 244 bits from the OS RNG) and return it to the caller.
        let (admin_api_key, generated_key) = match optional_string(args, "admin_api_key")? {
            Some(key) => (key.to_string(), false),
            None => match std::env::var("ISH_ADMIN_API_KEY") {
                Ok(key) => (key, false),
                Err(_) => (generate_admin_api_key(), true),
            },
        };
        let config = ControlPlaneConfig {
            host: host.to_string(),
            port,
            database_path: database_path.clone(),
            workspace: workspace.clone(),
            ui_dir,
            admin_api_key: admin_api_key.clone(),
            settings: settings(args, &workspace)?,
        };
        let server =
            ish_server::start_control_plane(config, Arc::new(AbiCoreHost)).map_err(|error| {
                match error {
                    ControlPlaneError::InvalidArgument(message) => invalid_argument(message),
                    other => other.to_string(),
                }
            })?;
        let handle = format!("{}{}", super::HANDLE_PREFIX, uuid::Uuid::new_v4().simple());
        let mut response = describe(&handle, &server);
        response["database_path"] = json!(database_path.to_string_lossy());
        response["workspace"] = json!(workspace.to_string_lossy());
        response["warnings"] = json!(server.warnings());
        if generated_key {
            response["admin_api_key"] = json!(admin_api_key);
        }
        servers().insert(handle, Arc::new(Mutex::new(server)));
        Ok(response)
    }

    fn generate_admin_api_key() -> String {
        format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    }

    pub(super) fn status(args: &Value) -> Result<Value, String> {
        let handle = handle_of(args)?;
        let server = servers()
            .get(handle)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| invalid_argument(format!("Unknown control plane handle '{handle}'")))?;
        let server = server.lock();
        let mut response = describe(handle, &server);
        response["running"] = json!(server.is_alive());
        response["uptime_seconds"] = json!(server.uptime().as_secs_f64());
        Ok(response)
    }

    pub(super) fn stop(args: &Value) -> Result<Value, String> {
        let handle = handle_of(args)?;
        let timeout_ms = match args.get("timeout_ms") {
            None | Some(Value::Null) => DEFAULT_STOP_TIMEOUT_MS,
            Some(value) => value
                .as_u64()
                .filter(|timeout| *timeout <= MAX_STOP_TIMEOUT_MS)
                .ok_or_else(|| {
                    invalid_argument(format!(
                        "timeout_ms must be an integer in 0..={MAX_STOP_TIMEOUT_MS}"
                    ))
                })?,
        };
        Ok(match stop_handle(handle, timeout_ms) {
            Some(drained) => json!({"stopped": true, "drained": drained}),
            None => json!({"stopped": false, "drained": false}),
        })
    }

    /// Takes the control plane `handle` out of the table; the result stops it, letting open connections
    /// finish for `timeout_ms`. `None` when the handle is unknown or already stopped.
    pub(super) fn detach(handle: &str, timeout_ms: u64) -> Option<Box<dyn FnOnce() + Send>> {
        let (_, server) = servers().remove(handle)?;
        Some(Box::new(move || {
            server.lock().shutdown(Duration::from_millis(timeout_ms));
        }))
    }

    /// Stop the control plane `handle`, letting open connections finish for `timeout_ms`: whether they
    /// drained; `None` when the handle is unknown or already stopped.
    pub(super) fn stop_handle(handle: &str, timeout_ms: u64) -> Option<bool> {
        let (_, server) = servers().remove(handle)?;
        let drained = server.lock().shutdown(Duration::from_millis(timeout_ms));
        Some(drained)
    }
}

#[cfg(test)]
mod tests {
    use crate::ffi::ish_invoke_json;
    use serde_json::{json, Value};

    fn call(op: &str, payload: Value) -> Value {
        serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
    }

    #[cfg(not(feature = "server"))]
    #[test]
    fn operations_report_feature_disabled_without_the_server_feature() {
        for op in [
            "control_plane.start",
            "control_plane.status",
            "control_plane.stop",
        ] {
            let out = call(op, json!({"handle": "cp_x"}));
            assert_eq!(out["ok"], false, "{op}: {out}");
            assert_eq!(out["code"], "feature_disabled", "{op}: {out}");
        }
    }

    #[cfg(feature = "server")]
    fn start_in(root: &std::path::Path) -> Value {
        start_with_key(root, "ffi-control-plane-admin-key-32-characters")
    }

    #[cfg(feature = "server")]
    fn start_with_key(root: &std::path::Path, admin_api_key: &str) -> Value {
        call(
            "control_plane.start",
            json!({
                "port": 0,
                "workspace": root.to_string_lossy(),
                "database_path": "control.sqlite3",
                "admin_api_key": admin_api_key,
            }),
        )
    }

    /// The control-state database is a link, whose target ish leaves as it is: the start says so.
    #[cfg(all(feature = "server", unix))]
    #[test]
    fn a_start_reports_that_its_database_is_not_private() {
        let root = tempfile::tempdir().unwrap();
        let private = start_in(root.path());
        assert_eq!(private["data"]["warnings"], json!([]), "{private}");
        call(
            "control_plane.stop",
            json!({"handle": private["data"]["handle"]}),
        );
        let linked_root = tempfile::tempdir().unwrap();
        let target = linked_root.path().join("real.db");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, linked_root.path().join("control.sqlite3")).unwrap();
        let linked = start_in(linked_root.path());
        call(
            "control_plane.stop",
            json!({"handle": linked["data"]["handle"]}),
        );
        let warnings = linked["data"]["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{linked}");
        assert_eq!(warnings[0]["code"], "store_not_private");
    }

    /// `GET path` on 127.0.0.1:`port` with the admin `key`: the raw answer, or `None` when nothing
    /// listens there.
    #[cfg(feature = "server")]
    fn admin_get(port: u64, key: &str, path: &str) -> Option<String> {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).ok()?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        Some(answer)
    }

    #[cfg(feature = "server")]
    #[test]
    fn start_status_stop_on_a_free_port() {
        use std::io::{Read, Write};
        let root = tempfile::tempdir().unwrap();
        // An admin key no other test's server knows: an authorized answer can only come from this server.
        let key = format!("ffi-control-plane-admin-{}", uuid::Uuid::new_v4().simple());
        let started = start_with_key(root.path(), &key);
        assert_eq!(started["ok"], true, "{started}");
        let data = &started["data"];
        let handle = data["handle"].as_str().unwrap().to_string();
        let port = data["port"].as_u64().unwrap();
        assert_ne!(port, 0);
        assert_eq!(data["host"], "127.0.0.1");
        assert_eq!(data["address"], format!("127.0.0.1:{port}"));
        assert_eq!(data["url"], format!("http://127.0.0.1:{port}"));
        assert!(root.path().join("control.sqlite3").exists());

        let status = call("control_plane.status", json!({"handle": handle}));
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["data"]["running"], true);
        assert_eq!(status["data"]["port"], port);
        assert!(status["data"]["uptime_seconds"].as_f64().unwrap() >= 0.0);

        // The health route answers over HTTP from the server's own runtime.
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.contains("\"status\":\"ok\""), "{reply}");
        let authorized = admin_get(port, &key, "/api/workflows").expect("the server is listening");
        assert!(authorized.starts_with("HTTP/1.1 200"), "{authorized}");

        let stopped = call(
            "control_plane.stop",
            json!({"handle": handle, "timeout_ms": 2000}),
        );
        assert_eq!(stopped["ok"], true, "{stopped}");
        assert_eq!(stopped["data"], json!({"stopped": true, "drained": true}));
        // The server no longer listens: its address refuses the connection, or (when another test's
        // listener took the freed port meanwhile) does not accept this server's admin key.
        if let Some(answer) = admin_get(port, &key, "/api/workflows") {
            assert!(!answer.starts_with("HTTP/1.1 200"), "{answer}");
        }

        // Double stop and status after stop.
        let again = call("control_plane.stop", json!({"handle": handle}));
        assert_eq!(again["data"], json!({"stopped": false, "drained": false}));
        let gone = call("control_plane.status", json!({"handle": handle}));
        assert_eq!(gone["ok"], false);
        assert_eq!(gone["code"], "invalid_argument");
    }

    #[cfg(feature = "server")]
    fn get_status(port: u64, key: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        stream
            .write_all(
                format!(
                    "GET /api/status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    #[cfg(feature = "server")]
    #[test]
    fn a_start_without_a_key_generates_one_and_returns_it() {
        if std::env::var_os("ISH_ADMIN_API_KEY").is_some() {
            return; // The environment key would be used instead.
        }
        let root = tempfile::tempdir().unwrap();
        let started = call(
            "control_plane.start",
            json!({"port": 0, "workspace": root.path().to_string_lossy()}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let key = started["data"]["admin_api_key"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        let port = started["data"]["port"].as_u64().unwrap();
        assert!(get_status(port, &key).starts_with("HTTP/1.1 200"));
        assert!(get_status(port, "wrong-key-wrong-key-wrong-key-wrong").starts_with("HTTP/1.1 401"));
        call(
            "control_plane.stop",
            json!({"handle": started["data"]["handle"]}),
        );

        // Each start gets its own key.
        let again = call(
            "control_plane.start",
            json!({"port": 0, "workspace": root.path().to_string_lossy(), "database_path": "b.sqlite3"}),
        );
        assert_ne!(again["data"]["admin_api_key"], json!(key));
        call(
            "control_plane.stop",
            json!({"handle": again["data"]["handle"]}),
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn an_explicit_key_is_used_and_not_echoed() {
        let root = tempfile::tempdir().unwrap();
        let started = start_in(root.path());
        assert_eq!(started["ok"], true, "{started}");
        assert!(started["data"].get("admin_api_key").is_none(), "{started}");
        let port = started["data"]["port"].as_u64().unwrap();
        assert!(
            get_status(port, "ffi-control-plane-admin-key-32-characters")
                .starts_with("HTTP/1.1 200")
        );
        call(
            "control_plane.stop",
            json!({"handle": started["data"]["handle"]}),
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn stop_of_unknown_handle_and_invalid_requests() {
        let unknown = call("control_plane.stop", json!({"handle": "cp_missing"}));
        assert_eq!(unknown["data"], json!({"stopped": false, "drained": false}));
        let root = tempfile::tempdir().unwrap();
        for (payload, needle) in [
            (json!({"port": 70000}), "port"),
            (json!({"port": 0, "host": ""}), "host"),
            (
                json!({"workspace": root.path().join("missing").to_string_lossy()}),
                "workspace",
            ),
            (
                json!({"workspace": root.path().to_string_lossy(), "admin_api_key": "short"}),
                "32",
            ),
        ] {
            let out = call("control_plane.start", payload);
            assert_eq!(out["ok"], false, "{out}");
            assert_eq!(out["code"], "invalid_argument", "{out}");
            assert!(out["error"].as_str().unwrap().contains(needle), "{out}");
        }
        let bad_timeout = call(
            "control_plane.stop",
            json!({"handle": "cp_missing", "timeout_ms": -1}),
        );
        assert_eq!(bad_timeout["code"], "invalid_argument");
        assert_eq!(
            call("control_plane.status", json!({}))["code"],
            "invalid_argument"
        );
    }

    #[cfg(feature = "server")]
    #[test]
    fn busy_port_fails_to_start() {
        let root = tempfile::tempdir().unwrap();
        let first = start_in(root.path());
        let port = first["data"]["port"].clone();
        let second = call(
            "control_plane.start",
            json!({
                "port": port,
                "workspace": root.path().to_string_lossy(),
                "database_path": "second.sqlite3",
                "admin_api_key": "ffi-control-plane-admin-key-32-characters",
            }),
        );
        assert_eq!(second["ok"], false, "{second}");
        assert!(
            second["error"].as_str().unwrap().contains("Bind"),
            "{second}"
        );
        call(
            "control_plane.stop",
            json!({"handle": first["data"]["handle"]}),
        );
    }

    /// The status line's code and the body of `method path` on 127.0.0.1:`port`.
    #[cfg(feature = "server")]
    fn admin_request(port: u64, key: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let code = answer.split(' ').nth(1).unwrap().parse().unwrap();
        let body = &answer[answer.find("\r\n\r\n").unwrap() + 4..];
        (code, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// A tool that needs approval.
    #[cfg(feature = "server")]
    struct Gated;

    #[cfg(feature = "server")]
    #[async_trait::async_trait]
    impl crate::engine::ToolBackend for Gated {
        fn name(&self) -> &str {
            "send"
        }
        fn description(&self) -> &str {
            "needs approval"
        }
        fn requires_approval(&self) -> Result<bool, String> {
            Ok(true)
        }
        async fn call(&self, _arguments: Value) -> Result<String, String> {
            Ok("sent".into())
        }
    }

    /// A run pauses for approval, the reviewer decides over the server's HTTP route, and the
    /// operation the SDKs resume with answers: once after an approval, never after a rejection.
    #[cfg(feature = "server")]
    #[test]
    fn a_reviewed_pause_resumes_once_when_approved_and_never_when_rejected() {
        for (decision, resumes) in [("approve", true), ("reject", false)] {
            let root = tempfile::tempdir().unwrap();
            let key = format!("ffi-control-plane-admin-{}", uuid::Uuid::new_v4().simple());
            let started = start_with_key(root.path(), &key);
            let port = started["data"]["port"].as_u64().unwrap();
            let database = root.path().join("control.sqlite3");

            let model = std::sync::Arc::new(crate::models::MockModel::new(vec![
                serde_json::from_value(json!({
                    "content": null,
                    "tool_calls": [{"id": "call-1", "name": "send", "arguments": {}}],
                    "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "latency_ms": 0.0
                }))
                .unwrap(),
            ]));
            let config = crate::engine::RunnerConfig {
                wal_logger: Some(crate::persistence::SqliteWalLogger::new(&database).unwrap()),
                ..Default::default()
            };
            let runner = crate::engine::CoreRunner::with_config(
                model,
                vec![std::sync::Arc::new(Gated)],
                2,
                Default::default(),
                config,
            );
            let paused = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(runner.run_with_history("tr".into(), None, "send it".into(), None));
            assert!(paused.is_err(), "the run pauses");

            let (code, listed) = admin_request(port, &key, "GET", "/api/approvals", "");
            assert_eq!(code, 200, "{listed}");
            let snapshot = listed["approvals"][0]["snapshot_id"].as_str().unwrap();
            let (code, resolved) = admin_request(
                port,
                &key,
                "POST",
                &format!("/api/approvals/{snapshot}/resolve"),
                &json!({"decision": decision}).to_string(),
            );
            assert_eq!(code, 200, "{resolved}");

            let store = call("persistence.create", json!({"path": database}));
            let resume = json!({
                "persistence_handle": store["data"]["handle"],
                "snapshot_id": snapshot,
                "approved": true,
            });
            let first = call("approval.resume.session.begin", resume.clone());
            assert_eq!(first["ok"], resumes, "{decision}: {first}");
            let second = call("approval.resume.session.begin", resume);
            assert_eq!(second["ok"], false, "{decision}: {second}");
            call("handle.close", json!({"handle": store["data"]["handle"]}));
            call(
                "control_plane.stop",
                json!({"handle": started["data"]["handle"]}),
            );
        }
    }
}

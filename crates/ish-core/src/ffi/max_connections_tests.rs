//! `max_connections` of the session HTTP server (`session.serve_http` options): a connection over the cap is
//! answered 503 Service Unavailable. (The agent HTTP server's option is tested in `http_listener`.)

use super::ish_invoke_json;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

fn call(op: &str, payload: Value) -> Value {
    serde_json::from_str(&ish_invoke_json(op, &payload.to_string())).unwrap()
}

fn data(op: &str, payload: Value) -> Value {
    let out = call(op, payload);
    assert_eq!(out["ok"], true, "{op}: {out}");
    out["data"].clone()
}

fn agent(persistence: &str) -> Value {
    json!({
        "name": "capped",
        "model_config": {"provider": "openai_chat", "name": "fixture", "base_url": "http://127.0.0.1:9/v1", "api_key": "fixture"},
        "persistence_handle": persistence,
    })
}

fn get(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"GET /api/sessions/x/config HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

/// Out of range, an option is refused with `invalid_argument` before anything listens; at its limit
/// it serves. (The agent HTTP server's are tested in `http_listener`.)
#[test]
fn session_http_server_options_over_their_limits_are_invalid_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let created = data(
        "persistence.create",
        json!({"path": path.to_str().unwrap()}),
    );
    let persistence = created["handle"].as_str().unwrap().to_string();
    let serve = |options: Value| {
        call(
            "session.serve_http",
            json!({"agent": agent(&persistence), "options": options}),
        )
    };
    for (field, value, message) in [
        (
            "max_connections",
            json!(10_001),
            "max_connections must be at most 10000",
        ),
        (
            "max_connections",
            json!(u64::MAX),
            "max_connections must be at most 10000",
        ),
        (
            "request_timeout_seconds",
            json!(86_400.5),
            "request_timeout_seconds must be at most 86400",
        ),
        (
            "request_timeout_seconds",
            json!(1e19),
            "request_timeout_seconds must be at most 86400",
        ),
        (
            "request_timeout_seconds",
            json!(1e30),
            "request_timeout_seconds must be at most 86400",
        ),
        (
            "keepalive_seconds",
            json!(1e30),
            "keepalive_seconds must be at most 86400",
        ),
    ] {
        let mut options = json!({"port": 0});
        options[field] = value;
        let refused = serve(options.clone());
        assert_eq!(refused["code"], "invalid_argument", "{options}: {refused}");
        assert_eq!(refused["error"], message, "{options}");
    }
    let served = serve(json!({
        "port": 0, "max_connections": 10_000, "request_timeout_seconds": 86_400, "keepalive_seconds": 86_400,
    }));
    assert_eq!(served["ok"], true, "{served}");
    let answer = get(served["data"]["port"].as_u64().unwrap() as u16);
    assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
    data("handle.close", json!({"handle": served["data"]["handle"]}));
    data("handle.close", json!({"handle": persistence}));
}

#[test]
fn a_keepalive_interval_is_at_least_one_millisecond() {
    let interval = super::sessions::keepalive_interval;
    assert_eq!(interval(1e-30), Duration::from_millis(1));
    assert_eq!(interval(0.0005), Duration::from_millis(1));
    assert_eq!(interval(0.25), Duration::from_millis(250));
}

#[test]
fn a_session_http_server_with_max_connections_2_answers_a_third_connection_503() {
    let dir = tempfile::tempdir().unwrap();
    let persistence = data(
        "persistence.create",
        json!({"path": dir.path().join("sessions.db").to_str().unwrap()}),
    )["handle"]
        .as_str()
        .unwrap()
        .to_string();
    let refused = call(
        "session.serve_http",
        json!({"agent": agent(&persistence), "options": {"port": 0, "max_connections": 1}}),
    );
    assert_eq!(refused["code"], "invalid_argument", "{refused}");
    let served = data(
        "session.serve_http",
        json!({"agent": agent(&persistence), "options": {"port": 0, "max_connections": 2}}),
    );
    let handle = served["handle"].as_str().unwrap().to_string();
    let port = served["port"].as_u64().unwrap() as u16;
    // Two connections held open fill the cap once the server has accepted them.
    let held: Vec<TcpStream> = (0..2)
        .map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap())
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut answer = get(port);
    while !answer.starts_with("HTTP/1.1 503") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        answer = get(port);
    }
    assert!(
        answer.starts_with("HTTP/1.1 503 Service Unavailable"),
        "{answer}"
    );
    drop(held);
    data("handle.close", json!({"handle": handle}));
    data("handle.close", json!({"handle": persistence}));
}

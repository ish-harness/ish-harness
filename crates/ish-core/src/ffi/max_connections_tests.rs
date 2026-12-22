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

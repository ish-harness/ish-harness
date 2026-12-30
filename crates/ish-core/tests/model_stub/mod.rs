//! Loopback model servers for the runs of the draft-model tests.

use ish_core::ffi::{ish_ffi_call, ish_ffi_free};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A model that asks for `calls`, one a turn, and then says "done". Answers its base URL and the models asked for.
pub fn model(calls: Vec<(&'static str, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
    slow(Duration::ZERO, calls)
}

/// [`model`] that waits `delay` before each answer.
pub fn slow(
    delay: Duration,
    calls: Vec<(&'static str, Value)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    std::thread::spawn(move || {
        let mut calls = calls.into_iter();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8]);
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            let length = head.split("content-length:").nth(1).unwrap();
            let length = length.lines().next().unwrap().trim().parse().unwrap();
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            seen.lock()
                .unwrap()
                .push(body["model"].as_str().unwrap().to_string());
            let (delta, finish) = match calls.next() {
                Some((name, arguments)) => (
                    json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                        "function": {"name": name, "arguments": arguments.to_string()}}]}),
                    "tool_calls",
                ),
                None => (json!({"content": "done"}), "stop"),
            };
            let said = json!({"choices": [{"index": 0, "delta": delta}]});
            let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}});
            let body = format!("data: {said}\n\ndata: {end}\n\ndata: [DONE]\n\n");
            std::thread::sleep(delay);
            // (a caller that gave up has closed the connection)
            let _ = write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });
    (url, asked)
}

/// The base URL of a server that accepts a request and never answers it.
pub fn silent() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    url
}

/// An operation through the C ABI, as the SDKs call it.
fn call(operation: &str, payload: &str) -> String {
    let operation = CString::new(operation).unwrap();
    let payload = CString::new(payload).unwrap();
    unsafe {
        let answer = ish_ffi_call(operation.as_ptr(), payload.as_ptr());
        let text = CStr::from_ptr(answer).to_string_lossy().into_owned();
        ish_ffi_free(answer);
        text
    }
}

/// `agent.run` of `members` with a sandbox, whose read-only tools are what a draft may call. A run that
/// outlasts the wait fails the test instead of holding it.
pub fn run(members: Value) -> Value {
    let root = tempfile::tempdir().unwrap();
    let created = call(
        "sandbox.create",
        &json!({"root_dir": root.path()}).to_string(),
    );
    let created: Value = serde_json::from_str(&created).unwrap();
    let mut request =
        json!({"user_prompt": "p", "sandbox_handle": created["data"]["handle"], "max_turns": 4});
    let members = members.as_object().unwrap().clone();
    request.as_object_mut().unwrap().extend(members);
    let (answer, answered) = std::sync::mpsc::channel();
    let payload = request.to_string();
    std::thread::spawn(move || answer.send(call("agent.run", &payload)));
    let out = answered
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("the run did not end: {request}"));
    serde_json::from_str(&out).unwrap()
}

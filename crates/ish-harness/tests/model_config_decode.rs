//! A model configuration read from JSON: a name the type lacks reaches Rust as written and is refused there; Rust gets `extra` as that member.

#[path = "../../ish-testkit/own_home.rs"]
mod own_home;

use ish_harness::{Agent, ModelConfig};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

/// Runs an agent with the configuration `member` is added to; answers the provider's first request, if any, and the run's error.
fn run_decoded(member: &str) -> (String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sent, got) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut part = [0; 4096];
            while let Ok(read @ 1..) = stream.read(&mut part) {
                request.extend_from_slice(&part[..read]);
                let text = String::from_utf8_lossy(&request);
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head.to_ascii_lowercase();
                let length = length.split("content-length:").nth(1);
                let length = length.and_then(|rest| rest.split("\r\n").next()?.trim().parse().ok());
                if body.len() >= length.unwrap_or(0) {
                    break;
                }
            }
            let _ = sent.send(String::from_utf8_lossy(&request).into_owned());
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let text = format!(
        r#"{{"provider":"openai_chat","name":"m","api_key":"fixture","base_url":"{url}",{member}}}"#
    );
    let config: ModelConfig = serde_json::from_str(&text).unwrap();
    let error = Agent::new()
        .model_config(config)
        .run("hi")
        .expect_err("the provider answers 400");
    (got.try_recv().unwrap_or_default(), error.to_string())
}

#[test]
fn a_name_a_model_configuration_read_from_json_lacks_is_refused() {
    let (sent, error) = run_decoded(r#""modle":1"#);
    assert!(error.contains("unknown option 'modle'"), "{error}");
    assert_eq!(sent, "");
}

#[test]
fn rust_gets_the_extra_of_a_model_configuration_read_from_json_as_extra() {
    let (sent, error) = run_decoded(r#""extra":{"temperature":1}"#);
    assert!(
        error.contains("extra member 'temperature' collides"),
        "{error}"
    );
    assert_eq!(sent, "");
}

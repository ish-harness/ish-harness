//! `remote_agent.run` against a local server: what it reads of a response and what its errors say.

use super::{ish_invoke_json, REMOTE_AGENT_ERROR_BODY_BYTES, REMOTE_AGENT_MAX_RESPONSE_BYTES};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

/// A local server for one request: it reads the request, then `answer` writes the response. Its
/// base URL and its thread.
fn serve_one(
    answer: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        // A run that fails before it connects fails the test, not the time of the whole test run.
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < deadline, "nobody connected");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        // The head, then the body its Content-Length names.
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        let body_start = loop {
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        };
        let head = String::from_utf8_lossy(&request[..body_start]).to_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while request.len() < body_start + length {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        answer(&mut stream);
    });
    (base, server)
}

/// The error of `remote_agent.run` against `url`.
fn run_error(url: &str) -> String {
    let result: Value = serde_json::from_str(&ish_invoke_json(
        "remote_agent.run",
        &json!({"url": url, "prompt": "hello", "api_key": "remote-agent-test-key", "timeout": 20})
            .to_string(),
    ))
    .unwrap();
    assert_eq!(result["ok"], false, "{result}");
    result["error"].as_str().unwrap().to_owned()
}

fn failed_with(body: impl Into<Vec<u8>>) -> String {
    let body = body.into();
    let (base, server) = serve_one(move |stream| {
        let _ = write!(
            stream,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(&body);
    });
    let error = run_error(&base);
    server.join().unwrap();
    error
}

#[test]
fn a_failed_response_is_repeated_whole_when_short_and_cut_when_long() {
    assert_eq!(
        failed_with("no such agent"),
        "RemoteAgent error (500): no such agent"
    );
    // A long body: the cut would fall inside a two-byte character.
    let long = format!("x{}", "é".repeat(1024 * 1024));
    let error = failed_with(long);
    let repeated = error
        .strip_prefix("RemoteAgent error (500): ")
        .and_then(|rest| rest.strip_suffix("… (truncated)"))
        .unwrap_or_else(|| panic!("{}", &error[..error.len().min(200)]));
    assert_eq!(repeated.len(), REMOTE_AGENT_ERROR_BODY_BYTES - 1);
    assert_eq!(
        repeated,
        format!("x{}", "é".repeat(REMOTE_AGENT_ERROR_BODY_BYTES / 2 - 1))
    );
}

/// A body that is not all UTF-8 is still cut between characters, not inside the last one.
#[test]
fn a_cut_body_with_a_bad_byte_does_not_end_in_half_a_character() {
    let mut body = vec![0xff];
    body.extend_from_slice("é".repeat(1024 * 1024).as_bytes());
    let error = failed_with(body);
    assert!(
        error.ends_with("é… (truncated)"),
        "{}",
        &error[error.len() - 40..]
    );
    assert_eq!(error.matches('\u{FFFD}').count(), 1);
}

#[test]
fn a_result_over_the_size_limit_is_refused_without_reading_it_whole() {
    let too_large =
        format!("RemoteAgent response is larger than {REMOTE_AGENT_MAX_RESPONSE_BYTES} bytes");
    // Declared: the body is never sent.
    let (base, server) = serve_one(|stream| {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            REMOTE_AGENT_MAX_RESPONSE_BYTES + 1
        );
        // Until the client has gone.
        let _ = stream.read(&mut [0u8; 1]);
    });
    assert_eq!(run_error(&base), too_large);
    server.join().unwrap();
    // Not declared: a chunked body that never ends.
    let (base, server) = serve_one(|stream| {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        let piece = vec![b' '; 64 * 1024];
        let sent_at_most = 4 * REMOTE_AGENT_MAX_RESPONSE_BYTES;
        let mut sent = 0;
        while sent < sent_at_most {
            if write!(stream, "{:x}\r\n", piece.len()).is_err()
                || stream.write_all(&piece).is_err()
                || stream.write_all(b"\r\n").is_err()
            {
                return;
            }
            sent += piece.len();
        }
        panic!("the client read {sent} bytes of a response over its limit");
    });
    assert_eq!(run_error(&base), too_large);
    server.join().unwrap();
}

#[test]
fn a_transport_error_names_the_origin_of_the_url_only() {
    // The server takes the request and closes without an answer.
    let (base, server) = serve_one(|_| {});
    let error = run_error(&format!("{base}/secret-path-token"));
    server.join().unwrap();
    assert!(error.contains(&format!("{base}/…")), "{error}");
    assert!(!error.contains("secret-path-token"), "{error}");
    assert!(!error.contains("remote-agent-test-key"), "{error}");
}

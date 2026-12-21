//! Client side of the supervisor's line protocol (Unix socket, or a Windows named pipe).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::Duration;

#[cfg(unix)]
type Conn = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Conn = std::fs::File;

#[cfg(unix)]
fn connect(endpoint: &str, timeout: Option<Duration>) -> io::Result<Conn> {
    let c = std::os::unix::net::UnixStream::connect(endpoint)?;
    c.set_read_timeout(timeout)?;
    c.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(c)
}

#[cfg(windows)]
fn connect(endpoint: &str, _timeout: Option<Duration>) -> io::Result<Conn> {
    // The pipe may be busy for a moment while the supervisor makes its next instance.
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for _ in 0..50 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
        {
            Ok(f) => return Ok(f),
            Err(e) if e.raw_os_error() == Some(231) => {
                last = e;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Sends one request line and returns the reply lines up to (not including) `END`.
pub fn request(endpoint: &str, line: &str, timeout: Option<Duration>) -> io::Result<Vec<String>> {
    let mut c = connect(endpoint, timeout)?;
    c.write_all(format!("{line}\n").as_bytes())?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if buf.ends_with(b"END\n") || buf == b"END\n" {
            break;
        }
        let n = c.read(&mut chunk)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "supervisor closed the connection",
                ));
            }
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok(text
        .lines()
        .filter(|l| *l != "END")
        .map(str::to_string)
        .collect())
}

pub fn answers(endpoint: &str) -> bool {
    request(endpoint, "PING", Some(Duration::from_secs(2)))
        .map(|r| r.first().map(|l| l == "OK").unwrap_or(false))
        .unwrap_or(false)
}

/// `k=v k=v ...` after the leading word.
pub fn kv(line: &str) -> HashMap<&str, &str> {
    line.split_whitespace()
        .skip(1)
        .filter_map(|p| p.split_once('='))
        .collect()
}

pub fn unhex(s: &str) -> String {
    if s == "-" {
        return String::new();
    }
    let b: Vec<u8> = (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect();
    String::from_utf8_lossy(&b).into_owned()
}

pub fn opt_i32(s: Option<&&str>) -> Option<i32> {
    s.and_then(|v| v.parse().ok())
}

//! Client side of the supervisor's line protocol (Unix socket, or a Windows named pipe).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::Duration;

#[cfg(unix)]
type Conn = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Conn = std::fs::File;

/// A supervisor as ish knows it: its control endpoint and its process (pid and creation time, 0 when unknown).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub endpoint: String,
    pub pid: u32,
    pub start: u64,
}

/// Unix: the socket lives in a folder only this user can enter (owner-only, owned by this user), so whoever
/// serves it is this user's.
#[cfg(unix)]
fn connect(server: &Server, timeout: Option<Duration>) -> io::Result<Conn> {
    let c = std::os::unix::net::UnixStream::connect(&server.endpoint)?;
    c.set_read_timeout(timeout)?;
    c.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(c)
}

/// Windows: pipe names are one namespace for every user, and once a supervisor has exited anyone may serve its
/// name. The client therefore only talks to the process ish recorded: the pipe's server must be the recorded pid
/// with the recorded creation time. It connects at the identification level, so a server cannot act as the
/// client.
#[cfg(windows)]
fn connect(server: &Server, _timeout: Option<Duration>) -> io::Result<Conn> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetNamedPipeServerProcessId(pipe: *mut std::ffi::c_void, pid: *mut u32) -> i32;
    }
    const SECURITY_IDENTIFICATION: u32 = 1 << 16;
    // The pipe may be busy for a moment while the supervisor makes its next instance.
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for _ in 0..50 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&server.endpoint)
        {
            Ok(f) => {
                let mut pid = 0u32;
                let ok =
                    unsafe { GetNamedPipeServerProcessId(f.as_raw_handle() as *mut _, &mut pid) }
                        != 0;
                let same = ok
                    && pid == server.pid
                    && (server.start == 0 || super::procid::start_time(pid) == Some(server.start));
                if !same {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the pipe is not served by the recorded job supervisor",
                    ));
                }
                return Ok(f);
            }
            Err(e) if e.raw_os_error() == Some(231) => {
                last = e;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Sends one request line and returns the reply lines up to (not including) `END`. With a `timeout`, no
/// complete reply within it is an error (`TimedOut` on Windows, `WouldBlock`/`TimedOut` on Unix).
pub fn request(server: &Server, line: &str, timeout: Option<Duration>) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    if let Some(limit) = timeout {
        // A pipe read has no timeout of its own: the exchange runs on a thread of its own, which ends when the
        // supervisor answers or goes away.
        let (tx, rx) = std::sync::mpsc::channel();
        let (server, line) = (server.clone(), line.to_string());
        std::thread::Builder::new()
            .name("ish-job-request".into())
            .spawn(move || {
                let _ = tx.send(exchange(&server, &line, None));
            })?;
        return rx.recv_timeout(limit).unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the job supervisor did not answer in time",
            ))
        });
    }
    exchange(server, line, timeout)
}

fn exchange(server: &Server, line: &str, timeout: Option<Duration>) -> io::Result<Vec<String>> {
    let mut c = connect(server, timeout)?;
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

pub fn answers(server: &Server) -> bool {
    request(server, "PING", Some(Duration::from_secs(2)))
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

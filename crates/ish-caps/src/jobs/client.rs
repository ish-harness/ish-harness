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

/// The connection could not be made (marks an error from [`connect`]): the supervisor cannot be reached.
#[derive(Debug)]
struct Unreachable(io::Error);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the job supervisor cannot be reached: {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

fn unreachable(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), Unreachable(e))
}

/// Whether `e` is a request that timed out on an established connection (the supervisor is there but did not
/// answer in time), as opposed to one that could not connect or whose connection broke.
pub fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) && !e.get_ref().is_some_and(|inner| inner.is::<Unreachable>())
}

/// Unix: the socket lives in a folder only this user can enter (owner-only, owned by this user), so whoever
/// serves it is this user's.
///
/// The connection itself is bounded by the request's time limit (10 s without one): a supervisor that is stopped
/// does not accept, and once its queue of connections is full a plain connect would wait for good.
#[cfg(unix)]
fn connect(server: &Server, timeout: Option<Duration>) -> io::Result<Conn> {
    let deadline = std::time::Instant::now() + timeout.unwrap_or(Duration::from_secs(10));
    let c = connect_by(&server.endpoint, deadline).map_err(unreachable)?;
    c.set_read_timeout(timeout)?;
    c.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(c)
}

/// Connects to the socket at `path` without waiting past `deadline`.
#[cfg(unix)]
fn connect_by(path: &str, deadline: std::time::Instant) -> io::Result<Conn> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = std::ffi::OsStr::new(path).as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the socket path is too long",
        ));
    }
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        addr.sun_len = len as u8;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let c = unsafe { Conn::from_raw_fd(fd) };
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    c.set_nonblocking(true)?;
    loop {
        let r = unsafe {
            libc::connect(
                c.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len,
            )
        };
        if r == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            // An interrupted wait came back here, and the connection was made meanwhile.
            Some(libc::EISCONN) => break,
            // The supervisor's queue of connections is full (Linux): try again until the deadline.
            Some(libc::EAGAIN) if !left.is_zero() => {
                std::thread::sleep(left.min(Duration::from_millis(10)));
            }
            Some(libc::EINPROGRESS | libc::EALREADY) => {
                let mut p = libc::pollfd {
                    fd: c.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let ms = left.as_millis().min(i32::MAX as u128) as libc::c_int;
                let ready = unsafe { libc::poll(&mut p, 1, ms) };
                // Interrupted: the next connect says that it is under way, or done.
                if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if ready <= 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the connection was not accepted in time",
                    ));
                }
                if let Some(e) = c.take_error()? {
                    return Err(e);
                }
                break;
            }
            Some(libc::EAGAIN) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the connection was not accepted in time",
                ))
            }
            _ => return Err(e),
        }
    }
    c.set_nonblocking(false)?;
    Ok(c)
}

/// Windows: pipe names are one namespace for every user, and once a supervisor has exited anyone may serve its
/// name. The client therefore only talks to the process ish recorded: the pipe's server must be the recorded pid
/// with the recorded creation time (a supervisor whose creation time is unknown is never talked to). It
/// connects at the identification level, so a server cannot act as the client.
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
                    && server.start != 0
                    && super::procid::start_time(pid) == Some(server.start);
                if !same {
                    return Err(unreachable(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the pipe is not served by the recorded job supervisor",
                    )));
                }
                return Ok(f);
            }
            Err(e) if e.raw_os_error() == Some(231) => {
                last = e;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(unreachable(e)),
        }
    }
    Err(last)
}

/// Sends one request line and returns the reply lines up to (not including) `END`. With a `timeout`, no
/// complete reply within it is an error (`TimedOut` on Windows, `WouldBlock`/`TimedOut` on Unix; see
/// [`timed_out`]). A reply cut off before `END` is an error.
pub fn request(server: &Server, line: &str, timeout: Option<Duration>) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    if let Some(limit) = timeout {
        // A pipe read has no timeout of its own: the exchange runs on a thread of its own. When the time is up,
        // its blocked pipe call is cancelled (`CancelSynchronousIo`; the pipe is opened for synchronous I/O),
        // so the thread ends and closes its connection rather than waiting for the supervisor.
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        extern "system" {
            fn CancelSynchronousIo(thread: *mut std::ffi::c_void) -> i32;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (server, line) = (server.clone(), line.to_string());
        let thread = std::thread::Builder::new()
            .name("ish-job-request".into())
            .spawn(move || {
                let _ = tx.send(exchange(&server, &line, None));
            })?;
        let result = match rx.recv_timeout(limit) {
            Ok(result) => result,
            Err(_) => {
                // The thread may be between calls when a cancel arrives: cancel until it has ended.
                let give_up = std::time::Instant::now() + Duration::from_secs(5);
                while !thread.is_finished() && std::time::Instant::now() < give_up {
                    unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the job supervisor did not answer in time",
                ))
            }
        };
        if thread.is_finished() {
            let _ = thread.join();
        }
        return result;
    }
    exchange(server, line, timeout)
}

/// The longest reply read from a supervisor: far above any real one, so a peer that never ends its reply cannot
/// grow ish's memory.
const MAX_REPLY: usize = 16 << 20;

fn exchange(server: &Server, line: &str, timeout: Option<Duration>) -> io::Result<Vec<String>> {
    let mut c = connect(server, timeout)?;
    c.write_all(format!("{line}\n").as_bytes())?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if buf.ends_with(b"END\n") || buf == b"END\n" {
            break;
        }
        let n = read(&mut c, &mut chunk, timeout)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the job supervisor closed the connection before the end of its reply",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_REPLY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the job supervisor's reply is too long",
            ));
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok(text
        .lines()
        .filter(|l| *l != "END")
        .map(str::to_string)
        .collect())
}

/// One read, at most `timeout` long however often a signal interrupts it. On Linux a read with a time limit is not
/// restarted after a signal's handler, whatever the handler asks for: a child of the process that ends (`SIGCHLD`) would
/// otherwise fail the request, and an end would be done over by ish itself, without what the supervisor knows.
fn read(c: &mut Conn, chunk: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
    let started = std::time::Instant::now();
    let mut done = c.read(chunk);
    while matches!(&done, Err(e) if e.kind() == io::ErrorKind::Interrupted) {
        let left = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
        if left.is_some_and(|left| left.is_zero()) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // (A pipe on Windows has no limit of its own, and no signals.)
        #[cfg(unix)]
        limit_read(c, left)?;
        done = c.read(chunk);
        #[cfg(unix)]
        let _ = c.set_read_timeout(timeout);
    }
    done
}

/// Gives the next read `left` at most. macOS refuses (`EINVAL`) to set this once the peer has closed; such a read does
/// not wait, so the refusal is nothing: the reply, or its end, is there to be read.
#[cfg(unix)]
fn limit_read(c: &Conn, left: Option<Duration>) -> io::Result<()> {
    match c.set_read_timeout(left) {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        set => set,
    }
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
    // By bytes: a reply is from another process, and text that is not hex must not panic here.
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b: Vec<u8> = s
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|[high, low]| Some(digit(*high)? << 4 | digit(*low)?))
        .collect();
    String::from_utf8_lossy(&b).into_owned()
}

pub fn opt_i32(s: Option<&&str>) -> Option<i32> {
    s.and_then(|v| v.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_that_is_not_hex_is_decoded_without_a_panic() {
        assert_eq!(unhex("6869"), "hi");
        assert_eq!(unhex("-"), "");
        assert_eq!(unhex("a\u{e9}"), "");
        assert_eq!(unhex("zz41\u{e9}"), "A");
    }

    /// A reply that goes on past the longest one read is an error.
    #[cfg(unix)]
    #[test]
    fn a_reply_without_an_end_is_given_up_at_its_longest() {
        let (server, _dir, served) = one_shot(|mut conn| {
            use std::io::Write;
            let line = [b'x'; 1 << 16];
            for _ in 0..(MAX_REPLY / line.len() + 2) {
                if conn.write_all(&line).is_err() {
                    break;
                }
            }
        });
        let error = exchange(&server, "LIST", Some(Duration::from_secs(10))).unwrap_err();
        served.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    }

    /// A server for one connection: it reads the request line, then `serve` does the rest with the
    /// connection.
    #[cfg(unix)]
    fn one_shot(
        serve: impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static,
    ) -> (Server, tempfile::TempDir, std::thread::JoinHandle<()>) {
        use std::io::BufRead;
        let dir = tempfile::Builder::new()
            .prefix("ish-c")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            let _ = std::io::BufReader::new(conn.try_clone().unwrap()).read_line(&mut line);
            serve(conn);
        });
        let server = Server {
            endpoint: path.to_string_lossy().into_owned(),
            pid: std::process::id(),
            start: 0,
        };
        (server, dir, handle)
    }

    /// A reply cut off before `END` (the supervisor went away mid-reply) is an error, not a short reply.
    #[cfg(unix)]
    #[test]
    fn a_reply_cut_before_its_end_is_an_error() {
        let (server, _dir, handle) = one_shot(|mut c| {
            let _ = c.write_all(b"CALL state=running\nJOB id=1 state=running\n");
        });
        let error = request(&server, "LIST", Some(Duration::from_secs(5))).unwrap_err();
        handle.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{error}");
        assert!(!timed_out(&error));
        let (server, _dir, handle) = one_shot(|mut c| {
            let _ = c.write_all(b"OK\nEND\n");
        });
        let reply = request(&server, "PING", Some(Duration::from_secs(5))).unwrap();
        handle.join().unwrap();
        assert_eq!(reply, vec!["OK".to_string()]);
    }

    /// Signals that arrive while the answer is waited for neither fail the request nor give it more time.
    #[cfg(unix)]
    #[test]
    fn signals_do_not_break_off_a_request() {
        let _signals = super::super::launch::wait_ready_tests::Interrupter::new();
        let (server, _dir, served) = one_shot(|mut c| {
            std::thread::sleep(Duration::from_millis(300));
            c.write_all(b"OK\nEND\n").unwrap();
        });
        let reply = request(&server, "ENDALL", Some(Duration::from_secs(10)));
        served.join().unwrap();
        assert_eq!(reply.unwrap(), ["OK"]);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (server, _dir, served) = one_shot(move |_c| {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        });
        let started = std::time::Instant::now();
        let error = request(&server, "LIST", Some(Duration::from_millis(300))).unwrap_err();
        assert!(timed_out(&error), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = tx.send(());
        served.join().unwrap();
    }

    /// A signal after the supervisor has answered and closed: the reply is still read.
    #[cfg(unix)]
    #[test]
    fn a_reply_is_read_after_its_sender_has_closed() {
        let (mut ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        theirs.write_all(b"OK\nEND\n").unwrap();
        drop(theirs);
        limit_read(&ours, Some(Duration::from_secs(1))).unwrap();
        let mut reply = String::new();
        std::io::Read::read_to_string(&mut ours, &mut reply).unwrap();
        assert_eq!(reply, "OK\nEND\n");
    }

    /// No answer in time on an established connection is a timeout; a supervisor whose socket cannot be
    /// connected to is not.
    #[cfg(unix)]
    #[test]
    fn a_timeout_is_told_from_a_failed_connection() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (server, dir, handle) = one_shot(move |_c| {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        });
        let error = request(&server, "LIST", Some(Duration::from_millis(200))).unwrap_err();
        assert!(timed_out(&error), "{error:?}");
        let _ = tx.send(());
        handle.join().unwrap();
        let gone = Server {
            endpoint: dir.path().join("missing").to_string_lossy().into_owned(),
            pid: std::process::id(),
            start: 0,
        };
        let error = request(&gone, "LIST", Some(Duration::from_millis(200))).unwrap_err();
        assert!(!timed_out(&error), "{error:?}");
    }

    /// A supervisor that does not accept connections (stopped) and whose queue of connections is full: the
    /// request gives up within its time limit, as a supervisor that cannot be reached, instead of waiting in
    /// `connect` for good.
    #[cfg(unix)]
    #[test]
    fn a_connection_that_is_never_accepted_is_given_up_in_time() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let dir = tempfile::Builder::new()
            .prefix("ish-c")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        // Fill its queue.
        let mut queued: Vec<OwnedFd> = Vec::new();
        for _ in 0..10_000 {
            let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            assert!(fd >= 0);
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            let c = std::os::unix::net::UnixStream::from(fd);
            let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
            for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
                *to = *from as libc::c_char;
            }
            let r = unsafe {
                libc::connect(
                    c.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            };
            if r != 0 {
                break;
            }
            queued.push(c.into());
        }
        let server = Server {
            endpoint: path.to_string_lossy().into_owned(),
            pid: std::process::id(),
            start: 0,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(request(&server, "LIST", Some(Duration::from_millis(500))));
        });
        let answer = rx.recv_timeout(Duration::from_secs(10));
        drop(queued);
        drop(listener);
        let error = answer
            .expect("the request returned in time")
            .expect_err("nothing answered");
        assert!(!timed_out(&error), "{error:?}");
    }

    #[cfg(windows)]
    mod pipe {
        use super::*;
        use std::os::windows::io::FromRawHandle;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                open_mode: u32,
                pipe_mode: u32,
                instances: u32,
                out_size: u32,
                in_size: u32,
                timeout: u32,
                security: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn ConnectNamedPipe(
                pipe: *mut std::ffi::c_void,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }

        /// A pipe this test process serves (one instance), its name, and the server end once a client has
        /// connected, read up to the request line.
        fn serve_once(
            serve: impl FnOnce(std::fs::File) + Send + 'static,
        ) -> (String, std::thread::JoinHandle<()>) {
            let name = format!(
                r"\\.\pipe\ish-client-test-{}",
                uuid::Uuid::new_v4().simple()
            );
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let pipe = unsafe {
                CreateNamedPipeW(wide.as_ptr(), 3, 0, 1, 4096, 4096, 0, std::ptr::null_mut())
            };
            assert!(!pipe.is_null() && pipe as isize != -1, "pipe created");
            let pipe = pipe as usize;
            let handle = std::thread::spawn(move || {
                let pipe = pipe as *mut std::ffi::c_void;
                unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) };
                let mut file = unsafe { std::fs::File::from_raw_handle(pipe) };
                let mut byte = [0u8; 1];
                while file.read(&mut byte).map(|n| n == 1).unwrap_or(false) && byte[0] != b'\n' {}
                serve(file);
            });
            (name, handle)
        }

        fn me(endpoint: &str, start: u64) -> Server {
            Server {
                endpoint: endpoint.to_string(),
                pid: std::process::id(),
                start,
            }
        }

        fn own_start() -> u64 {
            crate::jobs::procid::start_time(std::process::id()).unwrap()
        }

        /// The pipe's server is the recorded pid, but not the recorded process (another creation time), or
        /// the creation time is unknown: nothing is sent and the supervisor counts as unreachable.
        #[test]
        fn a_pipe_server_with_the_recorded_pid_but_another_creation_time_is_refused() {
            for start in [own_start() + 1, 0] {
                let (name, handle) = serve_once(|mut f| {
                    let _ = f.write_all(b"OK\nEND\n");
                });
                let error = request(&me(&name, start), "PING", Some(Duration::from_secs(5)));
                let error = error.unwrap_err();
                handle.join().unwrap();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
                assert!(!timed_out(&error));
            }
            let (name, handle) = serve_once(|mut f| {
                let _ = f.write_all(b"OK\nEND\n");
            });
            let reply = request(
                &me(&name, own_start()),
                "PING",
                Some(Duration::from_secs(5)),
            );
            handle.join().unwrap();
            assert_eq!(reply.unwrap(), vec!["OK".to_string()]);
        }

        /// A reply cut off before `END` is an error.
        #[test]
        fn a_reply_cut_before_its_end_is_an_error() {
            let (name, handle) = serve_once(|mut f| {
                let _ = f.write_all(b"CALL state=running\nJOB id=1\n");
            });
            let error = request(
                &me(&name, own_start()),
                "LIST",
                Some(Duration::from_secs(5)),
            )
            .unwrap_err();
            handle.join().unwrap();
            assert!(!timed_out(&error), "{error:?}");
        }

        /// When a request times out, its blocked exchange is cancelled: its connection closes at once (the
        /// server sees the client go), not when the supervisor finally answers.
        #[test]
        fn a_timed_out_request_closes_its_connection() {
            let (tx, rx) = std::sync::mpsc::channel();
            let (name, handle) = serve_once(move |mut f| {
                // Never answers; reports when the client end goes away.
                let mut byte = [0u8; 1];
                let _ = f.read(&mut byte);
                let _ = tx.send(());
            });
            let error = request(
                &me(&name, own_start()),
                "LIST",
                Some(Duration::from_millis(300)),
            )
            .unwrap_err();
            assert!(timed_out(&error), "{error:?}");
            let closed = rx.recv_timeout(Duration::from_secs(3)).is_ok();
            // Otherwise both ends stay blocked until the test process exits: nothing to join.
            if closed {
                handle.join().unwrap();
            }
            assert!(closed, "the timed-out request's connection was closed");
        }
    }
}

//! ish per-call job supervisor.
//!
//! One supervisor process runs per `bash` call. It is compiled by ish-caps's
//! build script with plain `rustc` (no crates; raw `extern "C"` bindings to
//! libc and the Win32 API) and embedded into the native library.
//!
//! Command line (written by ish-caps, not meant for people):
//!   ish-job-supervisor --id ID --socket PATH --ready-fd N --go-fd N --out FILE [--err FILE] --bglog FILE
//!       [--cwd DIR] [--timeout-ms N] [--term-grace-ms N] [--rotate-bytes N]
//!       [--call-command TEXT] [--verbatim] [--confine-… VALUE]... -- SHELL ARG...
//!
//! Start: once its socket listens, the supervisor writes `R` to `--ready-fd` and waits for `G` on `--go-fd`. It
//! starts the shell only then; a pipe that closes without it means ish has given up on this supervisor.
//!
//! Control protocol: one request per line, replies end with a line `END`.
//!   WAIT          block until the call has returned, then reply DONE + JOB lines
//!   LIST          reply CALL + JOB lines now
//!   CANCEL        stop the call's process group (as a timeout does)
//!   END <job>     end one job
//!   ENDALL        end every process of the call
//! Reply lines: `CALL k=v ...`, `JOB k=v ...`, `STOPPED pid=.. cmd=<hex>`,
//! `WARN cleanup_incomplete pids=1,2`, `WARN output_incomplete text=<hex>`, `WARN cgroup_unavailable text=<hex>`,
//! `OK k=v ...`, `ERR text`.

#![allow(dead_code)]
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::time::Instant;

#[path = "../src/jobs/end_limits.rs"]
mod end_limits;

/// Confining the shell, shared with the library.
#[path = "../src/confine/apply.rs"]
mod confine;
#[cfg(target_os = "linux")]
#[path = "../src/jobs/live_thread.rs"]
mod live_thread;

/// Open a file ish's output goes to, owner-only. Unix: mode 0600 from the moment it is created.
/// Windows: nothing to do; new files inherit the ACL of the folder they are created in.
fn private_open(path: &Path, append: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // The file is locked for as long as it is open, so that nobody masks it while it is written (see the
    // crate's `output_mask`). Windows: a file open for writing says so by itself.
    #[cfg(unix)]
    {
        extern "C" {
            fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
        }
        const LOCK_SH: std::os::raw::c_int = 1;
        unsafe { flock(std::os::fd::AsRawFd::as_raw_fd(&file), LOCK_SH) };
    }
    Ok(file)
}

/// Keeps the output folder of the call in use for as long as the answer is kept (see the crate's `output_lock`):
/// opens and holds the lock file ish made in it. `None` when the folder has none (a folder of the caller's).
fn hold_output_folder(out: &Path) -> Option<File> {
    let lock = out.parent()?.join(".ish-in-use");
    if !std::fs::symlink_metadata(&lock).ok()?.file_type().is_file() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x1 | 0x2); // read and write, not delete
    let file = options.open(&lock).ok()?;
    #[cfg(unix)]
    {
        extern "C" {
            fn flock(fd: std::os::raw::c_int, operation: std::os::raw::c_int) -> std::os::raw::c_int;
        }
        const LOCK_SH_NB: std::os::raw::c_int = 1 | 4;
        if unsafe { flock(std::os::fd::AsRawFd::as_raw_fd(&file), LOCK_SH_NB) } != 0 {
            return None;
        }
    }
    Some(file)
}

// ───────────────────────────── shared pieces ─────────────────────────────

/// Paths and the shell's command are taken as the OS gives them (not necessarily Unicode: a workspace path on
/// Linux may hold any bytes); the rest is text ish writes.
struct Args {
    id: String,
    socket: PathBuf,
    ready_fd: i64,
    /// Where ish says that the shell may be started (a descriptor on Unix, a handle on Windows).
    go_fd: i64,
    out: PathBuf,
    /// Where the call's stderr goes when not to `out` too.
    err: Option<PathBuf>,
    bglog: PathBuf,
    cwd: Option<PathBuf>,
    timeout_ms: u64,
    term_grace_ms: u64,
    rotate_bytes: u64,
    call_command: String,
    rlimit_cpu: u64,
    rlimit_as: u64,
    rlimit_strict_cpu: bool,
    rlimit_strict_as: bool,
    /// What the shell and every job are confined to (never the supervisor).
    confine: Option<confine::Policy>,
    /// Windows: the command's last argument goes on its command line as it is (`cmd.exe /C` takes no quoting).
    verbatim: bool,
    command: Vec<std::ffi::OsString>,
}

impl Args {
    /// The files of the call's output, in the order of its pipes: stdout's, and stderr's when it has its own.
    fn outputs(&self) -> Vec<&Path> {
        [Some(&self.out), self.err.as_ref()].into_iter().flatten().map(PathBuf::as_path).collect()
    }
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args_os().skip(1);
    let mut a = Args {
        id: String::new(),
        socket: PathBuf::new(),
        ready_fd: -1,
        go_fd: -1,
        out: PathBuf::new(),
        err: None,
        bglog: PathBuf::new(),
        cwd: None,
        timeout_ms: 0,
        term_grace_ms: 5000,
        rotate_bytes: 10 * 1024 * 1024,
        call_command: String::new(),
        rlimit_cpu: 0,
        rlimit_as: 0,
        rlimit_strict_cpu: false,
        rlimit_strict_as: false,
        confine: None,
        verbatim: false,
        command: Vec::new(),
    };
    while let Some(flag) = it.next() {
        if flag == "--" {
            a.command = it.by_ref().collect();
            break;
        }
        let flag = flag.to_string_lossy().into_owned();
        let mut raw = || it.next().ok_or_else(|| format!("missing value for {flag}"));
        let text = |v: std::ffi::OsString| v.into_string().map_err(|_| format!("{flag} is not text"));
        match flag.as_str() {
            "--id" => a.id = text(raw()?)?,
            "--socket" => a.socket = PathBuf::from(raw()?),
            "--ready-fd" => a.ready_fd = text(raw()?)?.parse().map_err(|_| "bad --ready-fd")?,
            "--go-fd" => a.go_fd = text(raw()?)?.parse().map_err(|_| "bad --go-fd")?,
            "--out" => a.out = PathBuf::from(raw()?),
            "--err" => a.err = Some(PathBuf::from(raw()?)),
            "--verbatim" => a.verbatim = true,
            "--bglog" => a.bglog = PathBuf::from(raw()?),
            "--cwd" => a.cwd = Some(PathBuf::from(raw()?)),
            "--timeout-ms" => a.timeout_ms = text(raw()?)?.parse().map_err(|_| "bad --timeout-ms")?,
            "--term-grace-ms" => a.term_grace_ms = text(raw()?)?.parse().map_err(|_| "bad --term-grace-ms")?,
            // Not 0: a log that may hold nothing would be rotated without end.
            "--rotate-bytes" => a.rotate_bytes = text(raw()?)?.parse().ok().filter(|n| *n > 0).ok_or("bad --rotate-bytes: at least 1")?,
            "--call-command" => a.call_command = text(raw()?)?,
            "--rlimit-cpu" => a.rlimit_cpu = text(raw()?)?.parse().map_err(|_| "bad --rlimit-cpu")?,
            "--rlimit-as" => a.rlimit_as = text(raw()?)?.parse().map_err(|_| "bad --rlimit-as")?,
            "--rlimit-strict-cpu" => a.rlimit_strict_cpu = true,
            "--rlimit-strict-as" => a.rlimit_strict_as = true,
            #[cfg(unix)]
            confined if confined.starts_with("--confine-") => a.confine.get_or_insert_with(Default::default).argument(confined, raw()?)?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if a.id.is_empty() || a.socket.as_os_str().is_empty() || a.command.is_empty() {
        return Err("--id, --socket and a command are required".into());
    }
    Ok(a)
}

/// The value of a tests-only switch. Only a supervisor built for tests (the crate's `test-hooks` feature) reads
/// one; in any other build a switch is unset and its name is not in the program.
#[cfg(ish_test_hooks)]
macro_rules! test_switch {
    ($name:literal) => {
        std::env::var_os($name)
    };
}
#[cfg(not(ish_test_hooks))]
macro_rules! test_switch {
    ($name:literal) => {
        None::<std::ffi::OsString>
    };
}

/// Tests only (`ISH_SUPERVISOR_TEST_END_REFUSED`): `END` and `ENDALL` send nothing to the processes they end, as
/// when ending them is not permitted, so every one of them survives.
fn end_refused() -> bool {
    static REFUSED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REFUSED.get_or_init(|| test_switch!("ISH_SUPERVISOR_TEST_END_REFUSED").is_some())
}

/// Tests only (`ISH_SUPERVISOR_TEST_REPLY_DELAY_MS`): every reply is written this long after it is made, so a
/// client can be gone before its reply is written.
fn reply_delay() {
    static DELAY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let ms = *DELAY.get_or_init(|| test_switch!("ISH_SUPERVISOR_TEST_REPLY_DELAY_MS").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(0));
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// The warning for a call whose output file could not be opened or written: the call's output is incomplete.
/// The longest request line a client may send; a connection that sends more without ending its line is closed.
const MAX_REQUEST: usize = 64 << 10;

fn output_warning(path: &Path, e: &std::io::Error) -> String {
    format!("WARN output_incomplete text={}", hex(&format!("the output could not be written to {}: {e}", path.display())))
}

/// The warning for a call whose output pipe could not be read: the call's output is incomplete.
fn unread_warning(path: &Path, e: &std::io::Error) -> String {
    format!("WARN output_incomplete text={}", hex(&format!("the output of the command could not be read for {}: {e}", path.display())))
}

/// Tests only (`ISH_SUPERVISOR_TEST_SLOW_SINK_MS`): each write of the call's output takes this long, so a
/// background writer keeps the pipe full while the call's output is taken.
fn slow_sink() {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let ms = *MS.get_or_init(|| test_switch!("ISH_SUPERVISOR_TEST_SLOW_SINK_MS").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(0));
    if ms > 0 {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The most of a job's or a stopped process's command that a reply carries, in bytes. A command line can be
/// longer than 100 KiB, and a reply names one per job, so uncut commands could pass the client's reply limit.
const MAX_SHOWN_COMMAND: usize = 4096;

/// [`hex`] of a command cut to [`MAX_SHOWN_COMMAND`] bytes at a character boundary; a cut one ends in `…`.
fn hex_command(command: &str) -> String {
    if command.len() <= MAX_SHOWN_COMMAND {
        return hex(command);
    }
    let mut end = MAX_SHOWN_COMMAND - "…".len();
    while !command.is_char_boundary(end) {
        end -= 1;
    }
    hex(&format!("{}…", &command[..end]))
}

fn hex(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        let _ = write!(o, "{b:02x}");
    }
    if o.is_empty() {
        o.push('-');
    }
    o
}

#[derive(Clone, Copy, Debug, Default)]
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
}

impl Exit {
    fn shown_code(&self) -> Option<i32> {
        self.code.or(self.signal.map(|s| 128 + s))
    }
}

fn opt(v: Option<i32>) -> String {
    v.map(|v| v.to_string()).unwrap_or_else(|| "-".into())
}

/// Background output after the call returned: `bglog`, rotated past a size.
struct BgSink {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    rotate: u64,
}

impl BgSink {
    fn new(path: PathBuf, rotate: u64) -> Self {
        BgSink { path, file: None, written: 0, rotate }
    }
    fn write(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.file.is_none() {
                // The folder is there since the call began. It is gone when the session was deleted, which
                // wants nothing of it back.
                self.settle();
                self.file = private_open(&self.path, true).ok();
                self.written = self.file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
                if self.file.is_none() {
                    return;
                }
            }
            if self.written >= self.rotate {
                // Past the limit: keep the previous file, start a new one. The previous one stays open until
                // the new one is: one of the two always says that the log is still written.
                let _old = self.file.take();
                self.rotate();
                self.file = private_open(&self.path, true).ok();
                self.written = 0;
                if self.file.is_none() {
                    return;
                }
            }
            let room = (self.rotate - self.written) as usize;
            let n = data.len().min(room);
            if let Some(f) = self.file.as_mut() {
                let _ = f.write_all(&data[..n]);
            }
            self.written += n as u64;
            data = &data[n..];
        }
    }
    /// Moves the log to `.1` and notes in `.pos` where the new one begins, counted from the first byte ever
    /// logged. While the file moves, `.pos` holds the position before and the one after (see the crate's
    /// `jobs::output`, which reads them).
    fn rotate(&self) {
        let begins = self.positions().first().copied().unwrap_or(0);
        let next = begins.saturating_add(self.written);
        self.note(format!("{begins} {next}\n"));
        let _ = fs::rename(&self.path, self.beside(".1"));
        self.note(format!("{next}\n"));
    }
    /// A writer that died while it rotated the log left both positions. Which holds is said before the log is
    /// opened again: a file as long as the one that was to be moved is that file.
    fn settle(&self) {
        if let [begins, next, ..] = self.positions()[..] {
            let length = fs::metadata(&self.path).map_or(0, |m| m.len());
            let holds = if length >= next.saturating_sub(begins) { begins } else { next };
            self.note(format!("{holds}\n"));
        }
    }
    fn beside(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    }
    fn positions(&self) -> Vec<u64> {
        let text = fs::read_to_string(self.beside(".pos")).unwrap_or_default();
        text.split_whitespace().map_while(|n| n.parse().ok()).collect()
    }
    fn note(&self, text: String) {
        let draft = self.beside(".pos.new");
        if private_open(&draft, false).and_then(|mut f| f.write_all(text.as_bytes())).is_ok() {
            let _ = fs::rename(&draft, self.beside(".pos"));
        }
    }
}

// ───────────────────────────────── Unix ──────────────────────────────────

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::raw::{c_char, c_int};
    #[cfg(target_os = "linux")]
    use std::os::raw::c_long;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }
    // `nfds_t`: `unsigned long` on Linux (glibc and musl alike), `unsigned int` on macOS.
    #[cfg(target_os = "linux")]
    type Nfds = std::os::raw::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Nfds = std::os::raw::c_uint;

    extern "C" {
        fn fork() -> c_int;
        fn setsid() -> c_int;
        #[cfg(target_os = "macos")]
        fn getsid(pid: c_int) -> c_int;
        fn getpid() -> c_int;
        fn kill(pid: c_int, sig: c_int) -> c_int;
        fn killpg(pg: c_int, sig: c_int) -> c_int;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn dup2(a: c_int, b: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn write(fd: c_int, buf: *const std::ffi::c_void, n: usize) -> isize;
        fn poll(fds: *mut PollFd, n: Nfds, timeout: c_int) -> c_int;
        fn execve(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char) -> c_int;
        fn chdir(path: *const c_char) -> c_int;
        fn setrlimit(resource: c_int, lim: *const [u64; 2]) -> c_int;
        fn geteuid() -> u32;
        fn getrlimit(resource: c_int, lim: *mut [u64; 2]) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
        fn sigprocmask(how: c_int, set: *const u64, old: *mut u64) -> c_int;
        fn ioctl(fd: c_int, request: std::os::raw::c_ulong, ...) -> c_int;
        fn _exit(code: c_int) -> !;
        #[cfg(target_os = "linux")]
        fn syscall(n: c_long, ...) -> c_long;
        #[cfg(target_os = "linux")]
        fn prctl(option: c_int, a2: u64, a3: u64, a4: u64, a5: u64) -> c_int;
        #[cfg(target_os = "macos")]
        fn proc_listallpids(buf: *mut c_int, size: c_int) -> c_int;
        #[cfg(target_os = "macos")]
        fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buf: *mut u8, size: c_int) -> c_int;
        #[cfg(target_os = "macos")]
        fn sysctl(name: *const c_int, namelen: std::os::raw::c_uint, oldp: *mut std::ffi::c_void, oldlenp: *mut usize, newp: *const std::ffi::c_void, newlen: usize) -> c_int;
    }

    const POLLIN: i16 = 1;
    const SIGTERM: c_int = 15;
    const SIGKILL: c_int = 9;
    const SIGPIPE: c_int = 13;
    #[cfg(target_os = "linux")]
    const SIGSTOP: c_int = 19;
    #[cfg(not(target_os = "linux"))]
    const SIGSTOP: c_int = 17;
    const WNOHANG: c_int = 1;
    #[cfg(target_os = "linux")]
    const SIGCHLD: c_int = 17;
    #[cfg(not(target_os = "linux"))]
    const SIGCHLD: c_int = 20;
    #[cfg(target_os = "linux")]
    const SIG_SETMASK: c_int = 2;
    #[cfg(not(target_os = "linux"))]
    const SIG_SETMASK: c_int = 3;
    #[cfg(target_os = "linux")]
    const FIONREAD: std::os::raw::c_ulong = 0x541B;
    #[cfg(not(target_os = "linux"))]
    const FIONREAD: std::os::raw::c_ulong = 0x4004_667F;

    /// Times the process table was read (`ISH_SUPERVISOR_TEST_SCAN_COUNT` writes it at exit).
    static SCANS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// What the supervisor inherited from whoever started it and must not keep or pass on: every descriptor
    /// above 2 but the two pipes of the start (a host whose descriptors are not close-on-exec would otherwise leave
    /// them open in the shell and every job), blocked signals, and signals set to be ignored (an ignored
    /// `SIGCHLD` makes the kernel reap the shell itself, so its exit would never be seen). `SIGPIPE` stays
    /// ignored in the supervisor (a write to a gone client fails instead) and is reset in the shell.
    fn reset_inherited(pipes: [i64; 2]) {
        close_inherited(pipes);
        let keep_sigchld = test_switch!("ISH_SUPERVISOR_TEST_KEEP_SIGCHLD").is_some();
        unsafe {
            let empty = [0u64; 16];
            sigprocmask(SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut());
            for sig in 1..32 {
                if sig == SIGPIPE || sig == SIGKILL || sig == SIGSTOP || (sig == SIGCHLD && keep_sigchld) {
                    continue;
                }
                signal(sig, 0);
            }
        }
    }
    /// Closes every descriptor above 2 but those in `keep`: all at once where the kernel can (`close_range`, Linux 5.9);
    /// else the ones the OS lists as open; else, with no list, every number below the hard descriptor limit (at most
    /// 2^20 of them). Tests only (`ISH_SUPERVISOR_TEST_CLOSE_BY=range|list|loop`): in that way alone.
    fn close_inherited(keep: [i64; 2]) {
        let only = test_switch!("ISH_SUPERVISOR_TEST_CLOSE_BY").and_then(|v| v.into_string().ok());
        let way = |name: &str| only.as_deref().map_or(true, |o| o == name);
        #[cfg(target_os = "linux")]
        if way("range") {
            const SYS_CLOSE_RANGE: c_long = 436;
            let range = |first: i64, last: i64| first > last || unsafe { syscall(SYS_CLOSE_RANGE, first as c_long, last as c_long, 0 as c_long) } == 0;
            let mut sorted = keep;
            sorted.sort_unstable();
            // The ranges between the kept ones.
            let (mut first, mut closed) = (3, true);
            for kept in sorted {
                if kept >= first {
                    closed &= range(first, kept - 1);
                    first = kept + 1;
                }
            }
            if closed && range(first, i64::from(u32::MAX)) {
                return;
            }
        }
        let dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
        let listed: Option<Vec<c_int>> = fs::read_dir(dir)
            .ok()
            .filter(|_| way("list"))
            .map(|d| d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect());
        let open = match listed {
            Some(open) => open,
            None if way("loop") => {
                let mut lim = [0u64; 2];
                // The hard limit: a descriptor may be open above a soft limit that was lowered after it was made.
                let limit = if unsafe { getrlimit(RLIMIT_NOFILE, &mut lim) } == 0 { lim[1] } else { 1024 };
                (3..limit.min(1 << 20) as c_int).collect()
            }
            None => Vec::new(),
        };
        for fd in open {
            if fd > 2 && !keep.contains(&i64::from(fd)) {
                unsafe { close(fd) };
            }
        }
    }
    /// At most this much output is read between two looks at requests and timers.
    const READ_PER_TURN: usize = 1 << 20;

    #[cfg(target_os = "linux")]
    const SYS_PIDFD_SEND_SIGNAL: c_long = 424;
    #[cfg(target_os = "linux")]
    const SYS_PIDFD_OPEN: c_long = 434;
    #[cfg(target_os = "linux")]
    const SYS_CLONE3: c_long = 435;

    fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    // ── process table ────────────────────────────────────────────────────

    #[derive(Clone, Debug)]
    pub struct Proc {
        pub pid: i32,
        pub ppid: i32,
        pub pgid: i32,
        #[allow(dead_code)]
        pub sid: i32,
        pub start: u64,
        pub state: char,
    }

    #[cfg(target_os = "linux")]
    fn parse_stat(pid: i32, text: &str) -> Option<Proc> {
        let close = text.rfind(')')?;
        let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
        // rest[0]=state rest[1]=ppid rest[2]=pgrp rest[3]=session ... rest[19]=starttime
        if rest.len() < 20 {
            return None;
        }
        let state = rest[0].chars().next()?;
        Some(Proc {
            pid,
            state: if state == 'Z' { super::live_thread::state(pid).unwrap_or(state) } else { state },
            ppid: rest[1].parse().ok()?,
            pgid: rest[2].parse().ok()?,
            sid: rest[3].parse().ok()?,
            start: rest[19].parse().ok()?,
        })
    }

    /// Whether the system says that no process has the id `pid`.
    fn no_such_process(pid: i32) -> bool {
        let failed = unsafe { kill(pid, 0) } != 0;
        failed && std::io::Error::last_os_error().raw_os_error() == Some(3) // ESRCH
    }

    #[cfg(target_os = "linux")]
    pub fn stat_of(pid: i32) -> Option<Proc> {
        parse_stat(pid, &fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// Set when the last `snapshot()` could not read the process table completely because the supervisor ran
    /// out of file descriptors (a scan then must not conclude that unlisted processes are gone).
    pub static SNAPSHOT_INCOMPLETE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[cfg(target_os = "linux")]
    pub fn snapshot() -> Vec<Proc> {
        let mut v = Vec::new();
        let mut incomplete = false;
        match fs::read_dir("/proc") {
            Ok(rd) => {
                for e in rd.flatten() {
                    if let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
                        match fs::read_to_string(format!("/proc/{pid}/stat")) {
                            Ok(t) => {
                                if let Some(p) = parse_stat(pid, &t) {
                                    v.push(p);
                                }
                            }
                            // EMFILE / ENFILE: the process may well exist.
                            Err(err) if matches!(err.raw_os_error(), Some(23) | Some(24)) => incomplete = true,
                            Err(_) => {}
                        }
                    }
                }
            }
            Err(_) => incomplete = true,
        }
        SNAPSHOT_INCOMPLETE.store(incomplete, std::sync::atomic::Ordering::SeqCst);
        v
    }

    /// A process macOS does not describe through `proc_pidinfo` to this user (one running as another user: a
    /// set-uid program a job started), from `sysctl(KERN_PROC_PID)`, which describes every process.
    #[cfg(target_os = "macos")]
    fn kinfo_of(pid: i32) -> Option<Proc> {
        let mut buf = [0u8; 648];
        let mut len = buf.len();
        let mib = [1 as c_int, 14, 1, pid]; // CTL_KERN, KERN_PROC, KERN_PROC_PID
        let r = unsafe { sysctl(mib.as_ptr(), 4, buf.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) };
        if r != 0 || len < 648 {
            return None;
        }
        let i32_at = |o: usize| i32::from_ne_bytes(buf[o..o + 4].try_into().unwrap());
        let found = i32_at(40); // p_pid
        if found != pid {
            return None;
        }
        let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap()) as u64; // p_starttime
        let usec = i32_at(8) as u64;
        Some(Proc {
            pid,
            ppid: i32_at(560), // e_ppid
            pgid: i32_at(564), // e_pgid
            sid: unsafe { getsid(pid) },
            start: sec * 1_000_000 + usec,
            // p_stat: SSTOP 4, SZOMB 5.
            state: match buf[36] {
                4 => 'T',
                5 => 'Z',
                _ => 'R',
            },
        })
    }

    #[cfg(target_os = "macos")]
    pub fn stat_of(pid: i32) -> Option<Proc> {
        let mut buf = [0u8; 136];
        let n = unsafe { proc_pidinfo(pid, 3, 0, buf.as_mut_ptr(), 136) };
        if n < 136 {
            return kinfo_of(pid);
        }
        let u32_at = |o: usize| u32::from_ne_bytes(buf[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_ne_bytes(buf[o..o + 8].try_into().unwrap());
        let status = u32_at(4);
        let sid = unsafe { getsid(pid) };
        Some(Proc {
            pid,
            ppid: u32_at(16) as i32,
            pgid: u32_at(100) as i32,
            sid,
            start: u64_at(120) * 1_000_000 + u64_at(128),
            // pbi_status: SSTOP 4, SZOMB 5.
            state: match status {
                4 => 'T',
                5 => 'Z',
                _ => 'R',
            },
        })
    }

    #[cfg(target_os = "macos")]
    pub fn snapshot() -> Vec<Proc> {
        let mut pids = vec![0 as c_int; 8192];
        loop {
            // Tests only (`ISH_SUPERVISOR_TEST_TABLE_FAILS`): the look fails while the file it names is there.
            let fails = test_switch!("ISH_SUPERVISOR_TEST_TABLE_FAILS").is_some_and(|file| Path::new(&file).exists());
            let n = if fails { -1 } else { unsafe { proc_listallpids(pids.as_mut_ptr(), (pids.len() * 4) as c_int) } };
            // A look that failed proves nothing gone.
            SNAPSHOT_INCOMPLETE.store(n <= 0, std::sync::atomic::Ordering::SeqCst);
            if n <= 0 {
                return Vec::new();
            }
            if (n as usize) < pids.len() {
                pids.truncate(n as usize);
                break;
            }
            let len = pids.len() * 2;
            pids.resize(len, 0);
        }
        pids.into_iter().filter(|p| *p > 0).filter_map(stat_of).collect()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn stat_of(_pid: i32) -> Option<Proc> {
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn snapshot() -> Vec<Proc> {
        Vec::new()
    }

    /// A process's command line as the OS gives it: its arguments joined by spaces (Linux `/proc/<pid>/cmdline`,
    /// macOS `KERN_PROCARGS2`, so both show the same text). `None` when it cannot be read.
    fn os_cmdline(pid: i32) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            let b = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let s = String::from_utf8_lossy(&b).replace('\0', " ");
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        #[cfg(target_os = "macos")]
        {
            // Layout: argc (int), the executable path, NUL padding, then argc NUL-terminated arguments.
            const CTL_KERN: c_int = 1;
            const KERN_ARGMAX: c_int = 8;
            const KERN_PROCARGS2: c_int = 49;
            let mut argmax: c_int = 0;
            let mut len = std::mem::size_of::<c_int>();
            let mib = [CTL_KERN, KERN_ARGMAX];
            let ok = unsafe { sysctl(mib.as_ptr(), 2, (&mut argmax as *mut c_int).cast(), &mut len, std::ptr::null(), 0) } == 0;
            let mut buf = vec![0u8; if ok && argmax > 0 { argmax as usize } else { 1 << 18 }];
            let mut len = buf.len();
            let mib = [CTL_KERN, KERN_PROCARGS2, pid];
            if unsafe { sysctl(mib.as_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) } != 0 || len < 4 {
                return None;
            }
            let buf = &buf[..len];
            let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?).max(0) as usize;
            let mut rest = &buf[4..];
            let path_end = rest.iter().position(|c| *c == 0)?;
            rest = &rest[path_end..];
            let first = rest.iter().position(|c| *c != 0)?;
            rest = &rest[first..];
            let args: Vec<String> =
                rest.split(|c| *c == 0).take(argc).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
            let s = args.join(" ");
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
        let _ = pid;
        None
    }

    // ── pidfd / identity-checked signalling ──────────────────────────────

    /// A pidfd of `pid`, or -1 where there are none or signals through them are refused (a seccomp filter that
    /// denies `pidfd_send_signal`): the process is then signalled with `kill` after a look at its start time.
    #[cfg(target_os = "linux")]
    fn pidfd_open(pid: i32) -> i32 {
        const ESRCH: i32 = 3;
        let fd = unsafe { syscall(SYS_PIDFD_OPEN, pid as c_long, 0 as c_long) as i32 };
        if fd >= 0
            && unsafe { syscall(SYS_PIDFD_SEND_SIGNAL, fd as c_long, 0 as c_long, 0 as c_long, 0 as c_long) } != 0
            && errno() != ESRCH
        {
            unsafe { close(fd) };
            return -1;
        }
        fd
    }
    #[cfg(not(target_os = "linux"))]
    fn pidfd_open(_pid: i32) -> i32 {
        -1
    }

    #[derive(Clone, Debug)]
    struct Entry {
        pid: i32,
        ppid: i32,
        pgid: i32,
        start: u64,
        pidfd: i32,
        root: (i32, u64),
        /// `true` when the supervisor could not tell which job this belongs to.
        unattributed: bool,
        /// Seen alive at the last refresh.
        seen: bool,
    }

    impl Entry {
        fn signal(&self, sig: c_int) -> bool {
            #[cfg(target_os = "linux")]
            {
                if self.pidfd >= 0 {
                    return unsafe {
                        syscall(SYS_PIDFD_SEND_SIGNAL, self.pidfd as c_long, sig as c_long, 0 as c_long, 0 as c_long)
                    } == 0;
                }
            }
            // No pidfd (macOS, old kernels, signals through pidfds denied): check start time, then signal.
            // The window between the check and the signal is documented.
            match stat_of(self.pid) {
                Some(p) if p.start == self.start => unsafe { kill(self.pid, sig) == 0 },
                _ => false,
            }
        }
        fn close(&mut self) {
            if self.pidfd >= 0 {
                unsafe { close(self.pidfd) };
                self.pidfd = -1;
            }
        }
    }

    struct Job {
        id: u32,
        key: (i32, u64),
        unattributed: bool,
        started_ms: u64,
        cmd: String,
        display_pid: i32,
        pgid: i32,
        exit: Option<Exit>,
        exited: bool,
        signal_sent: Option<i32>,
        /// Last state changed since a LIST reply carried it.
        dirty: bool,
    }

    /// Marks each job that has not exited by whether the kill left nothing of it: `survivors` names those with a
    /// process still there. A mark from an earlier look is taken back, as a process of the job can show after it.
    fn mark_jobs(jobs: &mut [Job], survivors: &[(i32, u64)]) {
        for j in jobs.iter_mut().filter(|j| !j.exited) {
            j.signal_sent = (!survivors.contains(&j.key)).then_some(SIGKILL);
        }
    }

    #[cfg(test)]
    mod mark_tests {
        use super::{mark_jobs, Job, SIGKILL};

        fn job(key: (i32, u64), exited: bool) -> Job {
            Job { id: 1, key, unattributed: false, started_ms: 0, cmd: String::new(), display_pid: key.0, pgid: key.0, exit: None, exited, signal_sent: None, dirty: false }
        }

        #[test]
        fn a_job_whose_late_child_survives_is_not_reported_killed() {
            let mut jobs = [job((10, 1), false), job((20, 2), false), job((30, 3), true)];
            mark_jobs(&mut jobs, &[]);
            assert_eq!(jobs.iter().map(|j| j.signal_sent).collect::<Vec<_>>(), [Some(SIGKILL), Some(SIGKILL), None]);
            // a child of the first job showed after that look, and could not be ended
            mark_jobs(&mut jobs, &[(10, 1)]);
            assert_eq!(jobs.iter().map(|j| j.signal_sent).collect::<Vec<_>>(), [None, Some(SIGKILL), None]);
        }
    }

    // ── cgroup v2 ────────────────────────────────────────────────────────

    #[cfg(target_os = "linux")]
    struct Cgroup {
        dir: PathBuf,
        sticky: Option<i32>,
        no_kill_file: bool,
    }

    #[cfg(target_os = "linux")]
    impl Cgroup {
        fn create(id: &str) -> Option<Cgroup> {
            if test_switch!("ISH_SUPERVISOR_NO_CGROUP").is_some() {
                return None;
            }
            let own = fs::read_to_string("/proc/self/cgroup").ok()?;
            let rel = own.lines().find_map(|l| l.strip_prefix("0::"))?.trim().to_string();
            let base = PathBuf::from("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
            Self::remove_left_behind(&base);
            let dir = base.join(format!("ish-call-{id}"));
            fs::create_dir(&dir).ok()?;
            if !dir.join("cgroup.procs").exists() {
                let _ = fs::remove_dir(&dir);
                return None;
            }
            let sticky = test_switch!("ISH_SUPERVISOR_TEST_STICKY_PID").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok());
            Some(Cgroup { dir, sticky, no_kill_file: test_switch!("ISH_SUPERVISOR_TEST_NO_CGROUP_KILL").is_some() })
        }
        /// The cgroups of calls whose supervisor was killed (it removes its own when it ends): this user's, empty,
        /// and created more than a minute ago, so a cgroup another supervisor has just made and not yet filled is
        /// left alone. A cgroup that still has processes cannot be removed.
        fn remove_left_behind(base: &Path) {
            let Ok(entries) = fs::read_dir(base) else { return };
            for e in entries.flatten() {
                if !e.file_name().to_string_lossy().starts_with("ish-call-") {
                    continue;
                }
                let Ok(meta) = e.metadata() else { continue };
                let age = meta.modified().ok().and_then(|t| t.elapsed().ok());
                let procs = fs::read_to_string(e.path().join("cgroup.procs")).ok();
                if Self::left_behind(std::os::unix::fs::MetadataExt::uid(&meta), unsafe { geteuid() }, age, procs.as_deref()) {
                    let _ = fs::remove_dir(e.path());
                }
            }
        }
        /// Whether an earlier call's cgroup folder is one to remove: made by user `me`, more than a minute old, and
        /// with no process in it (`procs` is its `cgroup.procs`; unreadable is not empty).
        fn left_behind(owner: u32, me: u32, age: Option<Duration>, procs: Option<&str>) -> bool {
            owner == me && age.is_some_and(|age| age > Duration::from_secs(60)) && procs.is_some_and(|p| p.trim().is_empty())
        }
        fn procs(&self) -> Vec<i32> {
            let mut v: Vec<i32> = fs::read_to_string(self.dir.join("cgroup.procs"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .collect();
            if let Some(s) = self.sticky {
                if !v.contains(&s) {
                    v.push(s);
                }
            }
            v
        }
        fn wait_empty(&self, limit: Duration) -> Vec<i32> {
            let end = Instant::now() + limit;
            loop {
                let p = self.procs();
                if p.is_empty() || Instant::now() >= end {
                    return p;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn kill_pids(&self, pids: &[i32]) {
            for &p in pids {
                if Some(p) == self.sticky {
                    continue;
                }
                unsafe { kill(p, SIGKILL) };
            }
        }
        /// Ends every process in the cgroup; returns the PIDs still listed after the deadlines, none of which is
        /// after `until`.
        fn kill_all(&self, until: Instant) -> Vec<i32> {
            let left = |limit: Duration| until.saturating_duration_since(Instant::now()).min(limit);
            let has_kill = !self.no_kill_file && self.dir.join("cgroup.kill").exists();
            if has_kill {
                let _ = fs::write(self.dir.join("cgroup.kill"), "1");
                return self.wait_empty(left(end_limits::GONE_WAIT));
            }
            let _ = fs::write(self.dir.join("cgroup.freeze"), "1");
            let end = Instant::now() + left(end_limits::STOP_WAIT);
            let mut frozen = false;
            while Instant::now() < end {
                let ev = fs::read_to_string(self.dir.join("cgroup.events")).unwrap_or_default();
                if ev.lines().any(|l| l.trim() == "frozen 1") {
                    frozen = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if frozen {
                let pids = self.procs();
                self.kill_pids(&pids);
                let _ = fs::write(self.dir.join("cgroup.freeze"), "0");
                return self.wait_empty(left(end_limits::GONE_WAIT));
            }
            // Never confirmed frozen: kill what is found and repeat until empty or 2 s more.
            let end = Instant::now() + left(end_limits::GONE_WAIT);
            loop {
                let pids = self.procs();
                if pids.iter().all(|p| Some(*p) == self.sticky) && self.sticky.is_none() {
                    break;
                }
                self.kill_pids(&pids);
                std::thread::sleep(Duration::from_millis(10));
                let left = self.procs();
                if left.is_empty() || Instant::now() >= end {
                    let _ = fs::write(self.dir.join("cgroup.freeze"), "0");
                    return left;
                }
            }
            let _ = fs::write(self.dir.join("cgroup.freeze"), "0");
            Vec::new()
        }
    }

    // ── supervisor state ─────────────────────────────────────────────────

    struct Client {
        stream: UnixStream,
        buf: Vec<u8>,
        waiting: bool,
        dead: bool,
    }

    struct Sup {
        a: Args,
        me: i32,
        bash: i32,
        group: i32,
        bash_start: u64,
        bash_exit: Option<Exit>,
        spawn_error: Option<String>,
        entries: HashMap<i32, Entry>,
        exits: HashMap<i32, (Option<u64>, Exit)>,
        jobs: Vec<Job>,
        next_job: u32,
        call_done: bool,
        timed_out: bool,
        cancelled: bool,
        kill_at: Option<Instant>,
        kill_sent: bool,
        group_deadline: Option<Instant>,
        stopped: Vec<(i32, String)>,
        /// The files of the call's output: one, or one for stdout and one for stderr.
        outs: Vec<Option<File>>,
        /// The pipes of the call's outputs.
        sources: Vec<Source>,
        bg: BgSink,
        started: Instant,
        warnings: Vec<String>,
        /// The call's output file could not be opened or written; reported once, as a warning.
        out_failed: bool,
        /// Since when no look at the running shell has succeeded, and whether that was reported.
        blind_since: Option<Instant>,
        blind_reported: bool,
        #[cfg(target_os = "linux")]
        cg: Option<Cgroup>,
        tracking: &'static str,
        cgroup_on: bool,
        last_change: Instant,
        ended_all: bool,
        /// ish has been given the call's result (a `DONE` reply to `WAIT`).
        waited: bool,
        /// Jobs whose change the reply being written carries: no longer `dirty` once it has been written.
        reported: Vec<u32>,
    }


    fn decode_status(st: c_int) -> Exit {
        let sig = st & 0x7f;
        if sig == 0 {
            Exit { code: Some((st >> 8) & 0xff), signal: None }
        } else {
            Exit { code: None, signal: Some(sig) }
        }
    }

    /// The descriptor limit the supervisor inherited, restored in the shell it starts: the supervisor holds one
    /// pidfd per tracked process, so it raises its own soft limit, but the call's processes see the original.
    static ORIG_NOFILE: [std::sync::atomic::AtomicU64; 2] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];
    #[cfg(target_os = "linux")]
    const RLIMIT_NOFILE: c_int = 7;
    #[cfg(not(target_os = "linux"))]
    const RLIMIT_NOFILE: c_int = 8;

    fn raise_nofile() {
        use std::sync::atomic::Ordering::SeqCst;
        let mut lim = [0u64; 2];
        if unsafe { getrlimit(RLIMIT_NOFILE, &mut lim) } != 0 {
            return;
        }
        ORIG_NOFILE[0].store(lim[0], SeqCst);
        ORIG_NOFILE[1].store(lim[1], SeqCst);
        #[cfg(target_os = "linux")]
        let cap: u64 = 1 << 20;
        #[cfg(not(target_os = "linux"))]
        let cap: u64 = 10240;
        let want = lim[1].min(cap);
        if want > lim[0] {
            let _ = unsafe { setrlimit(RLIMIT_NOFILE, &[want, lim[1]]) };
        }
    }

    /// Waits for `G` on the pipe `fd`, and closes it. `false`: the pipe closed without it.
    fn told_to_go(fd: c_int) -> bool {
        let mut pipe = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        let mut byte = [0u8; 1];
        pipe.read_exact(&mut byte).is_ok() && byte == *b"G"
    }

    pub fn run(a: Args) -> i32 {
        reset_inherited([a.ready_fd, a.go_fd]);
        unsafe {
            setsid();
        }
        raise_nofile();
        let _ = fs::remove_file(&a.socket);
        let listener = match UnixListener::bind(&a.socket) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("bind {}: {e}", a.socket.display());
                return 2;
            }
        };
        let _ = fs::set_permissions(&a.socket, fs::Permissions::from_mode(0o600));
        #[cfg(target_os = "linux")]
        unsafe {
            prctl(36, 1, 0, 0, 0); // PR_SET_CHILD_SUBREAPER
        }
        #[cfg(target_os = "linux")]
        let cg = Cgroup::create(&a.id);
        let _output_folder = hold_output_folder(&a.out); // until this process exits
        let (mut outs, mut out_error) = (Vec::new(), None);
        let (mut sources, mut writers) = (Vec::new(), Vec::new());
        for path in a.outputs() {
            outs.push(private_open(path, false).map_err(|e| out_error = Some(output_warning(path, &e))).ok());
            let Ok((r, w)) = std::io::pipe() else { return 2 };
            sources.push(Source { file: File::from(std::os::fd::OwnedFd::from(r)), open: true });
            writers.push(w);
        }

        // Readiness: the socket is listening; tell ish and detach from its stdio
        // before bash starts.
        if a.ready_fd >= 0 {
            unsafe {
                write(a.ready_fd as c_int, b"R".as_ptr().cast(), 1);
                close(a.ready_fd as c_int);
            }
        }
        // ish may have given up before the byte reached it, and run the command itself: the shell starts only on
        // its word.
        if a.go_fd >= 0 && !told_to_go(a.go_fd as c_int) {
            let _ = fs::remove_file(&a.socket);
            return 2;
        }
        if let Ok(null) = OpenOptions::new().read(true).write(true).open("/dev/null") {
            for fd in 0..3 {
                unsafe { dup2(null.as_raw_fd(), fd) };
            }
        }
        // Diagnostics only: keep the supervisor's own stderr in a file when asked.
        if let Some(path) = std::env::var_os("ISH_SUPERVISOR_STDERR") {
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
                unsafe { dup2(f.as_raw_fd(), 2) };
            }
        }

        let me = unsafe { getpid() };
        let mut s = Sup {
            bg: BgSink::new(a.bglog.clone(), a.rotate_bytes),
            a,
            me,
            bash: 0,
            group: 0,
            bash_start: 0,
            bash_exit: None,
            spawn_error: None,
            entries: HashMap::new(),
            exits: HashMap::new(),
            jobs: Vec::new(),
            next_job: 1,
            call_done: false,
            timed_out: false,
            cancelled: false,
            kill_at: None,
            kill_sent: false,
            group_deadline: None,
            stopped: Vec::new(),
            outs,
            sources: Vec::new(),
            out_failed: out_error.is_some(),
            started: Instant::now(),
            warnings: out_error.into_iter().collect(),
            reported: Vec::new(),
            #[cfg(target_os = "linux")]
            cg,
            tracking: if cfg!(target_os = "linux") { "subreaper" } else { "session" },
            cgroup_on: false,
            last_change: Instant::now(),
            blind_since: None,
            blind_reported: false,
            ended_all: false,
            waited: false,
        };
        #[cfg(target_os = "linux")]
        {
            s.cgroup_on = s.cg.is_some();
        }
        s.spawn(writers[0].as_raw_fd(), writers[writers.len() - 1].as_raw_fd());
        drop(writers); // the write ends live on in bash and its descendants only
        s.sources = sources;
        s.main_loop(listener);
        #[cfg(target_os = "linux")]
        if let Some(cg) = &s.cg {
            for _ in 0..20 {
                if fs::remove_dir(&cg.dir).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = fs::remove_file(&s.a.socket);
        if let Some(path) = test_switch!("ISH_SUPERVISOR_TEST_SCAN_COUNT") {
            let _ = fs::write(path, SCANS.load(std::sync::atomic::Ordering::Relaxed).to_string());
        }
        0
    }

    /// The steps of confining the shell, in the report of a start that failed, are above this.
    const CONFINE_STEP: u8 = 16;

    /// One of the call's output pipes, read here.
    struct Source {
        file: File,
        open: bool,
    }

    impl Sup {
        fn spawn(&mut self, out_fd: RawFd, stderr_fd: RawFd) {
            use std::os::unix::ffi::OsStrExt;
            let cstr = |s: &std::ffi::OsStr| CString::new(s.as_bytes().iter().copied().filter(|b| *b != 0).collect::<Vec<u8>>()).unwrap();
            let argv_c: Vec<CString> = confine::command(self.a.confine.as_ref(), &self.a.command).iter().map(|s| cstr(s)).collect();
            let mut argv: Vec<*const c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
            argv.push(std::ptr::null());
            let env_c: Vec<CString> = std::env::vars_os()
                .filter(|(k, _)| !k.to_string_lossy().starts_with("ISH_SUPERVISOR_"))
                .filter_map(|(k, v)| {
                    let mut b = k.into_encoded_bytes();
                    b.push(b'=');
                    b.extend(v.into_encoded_bytes());
                    b.retain(|c| *c != 0);
                    CString::new(b).ok()
                })
                .collect();
            let mut envp: Vec<*const c_char> = env_c.iter().map(|c| c.as_ptr()).collect();
            envp.push(std::ptr::null());
            let cwd_c = self.a.cwd.as_deref().map(|c| cstr(c.as_os_str()));
            let (rl_cpu, rl_as) = (self.a.rlimit_cpu, self.a.rlimit_as);
            let (rl_strict_cpu, rl_strict_as) = (self.a.rlimit_strict_cpu, self.a.rlimit_strict_as);
            let path_c = argv_c[0].clone();
            let confined = match self.a.confine.as_ref().map(|policy| confine::Prepared::new(policy, self.a.cwd.as_deref())).transpose() {
                Ok(confined) => confined,
                Err(e) => {
                    self.spawn_error = Some(format!("could not confine the command: {e}"));
                    return;
                }
            };
            let null = OpenOptions::new().read(true).open("/dev/null").ok();
            let null_fd = null.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
            let (er, ew) = match std::io::pipe() {
                Ok(p) => p,
                Err(e) => {
                    self.spawn_error = Some(format!("pipe: {e}"));
                    return;
                }
            };
            let err_fd = ew.as_raw_fd();

            // Tests only: the cgroup's files cannot be opened, so the shell runs outside it.
            #[cfg(target_os = "linux")]
            let cg_opens = test_switch!("ISH_SUPERVISOR_TEST_CGROUP_UNOPENED").is_none();
            #[cfg(target_os = "linux")]
            let cg_dir_file = self.cg.as_ref().filter(|_| cg_opens).and_then(|c| File::open(&c.dir).ok());
            #[cfg(target_os = "linux")]
            let cg_procs_file = self.cg.as_ref().filter(|_| cg_opens).and_then(|c| OpenOptions::new().write(true).open(c.dir.join("cgroup.procs")).ok());
            #[cfg(target_os = "linux")]
            let cg_procs_fd = cg_procs_file.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
            // Tests only: placing the shell in its cgroup fails, as when the kernel refuses the move.
            let place_fails = cfg!(target_os = "linux") && test_switch!("ISH_SUPERVISOR_TEST_CGROUP_PLACE_FAILS").is_some();

            // The child runs between fork and exec: raw calls only.
            let child_body = move |place_in_cgroup: bool| -> ! {
                unsafe {
                    // Out of the terminal ish runs in; a confined command may not start in it.
                    if setsid() < 0 && confined.is_some() {
                        let e = [CONFINE_STEP + confine::OWN_SESSION, errno() as u8];
                        write(err_fd, e.as_ptr().cast(), 2);
                        _exit(127);
                    }
                    if place_in_cgroup && cg_procs_fd_value() >= 0 && place_fails {
                        let e = [1u8, 13u8]; // EACCES
                        write(err_fd, e.as_ptr().cast(), 2);
                        _exit(127);
                    }
                    if place_in_cgroup && cg_procs_fd_value() >= 0 {
                        let mut buf = [0u8; 24];
                        let mut n = getpid() as u32;
                        let mut i = buf.len();
                        if n == 0 {
                            i -= 1;
                            buf[i] = b'0';
                        }
                        while n > 0 {
                            i -= 1;
                            buf[i] = b'0' + (n % 10) as u8;
                            n /= 10;
                        }
                        if write(cg_procs_fd_value(), buf[i..].as_ptr().cast(), buf.len() - i) < 0 {
                            let e = [1u8, errno() as u8];
                            write(err_fd, e.as_ptr().cast(), 2);
                            _exit(127);
                        }
                    }
                    if let Some(c) = &cwd_c {
                        if chdir(c.as_ptr()) != 0 {
                            let e = [2u8, errno() as u8];
                            write(err_fd, e.as_ptr().cast(), 2);
                            _exit(127);
                        }
                    }
                    if rl_cpu > 0 {
                        let lim = [rl_cpu, rl_cpu];
                        if setrlimit(0, &lim) != 0 && rl_strict_cpu {
                            let e = [4u8, errno() as u8];
                            write(err_fd, e.as_ptr().cast(), 2);
                            _exit(127);
                        }
                    }
                    if rl_as > 0 {
                        #[cfg(target_os = "linux")]
                        const RLIMIT_AS: c_int = 9;
                        #[cfg(not(target_os = "linux"))]
                        const RLIMIT_AS: c_int = 5;
                        let lim = [rl_as, rl_as];
                        if setrlimit(RLIMIT_AS, &lim) != 0 && rl_strict_as {
                            let e = [4u8, errno() as u8];
                            write(err_fd, e.as_ptr().cast(), 2);
                            _exit(127);
                        }
                    }
                    {
                        let lim = [ORIG_NOFILE[0].load(std::sync::atomic::Ordering::SeqCst), ORIG_NOFILE[1].load(std::sync::atomic::Ordering::SeqCst)];
                        if lim[1] != 0 {
                            setrlimit(RLIMIT_NOFILE, &lim);
                        }
                    }
                    if null_fd >= 0 {
                        dup2(null_fd, 0);
                    }
                    dup2(out_fd, 1);
                    dup2(stderr_fd, 2);
                    signal(SIGPIPE, 0);
                    if let Some(confined) = &confined {
                        if let Err((step, errno)) = confined.apply() {
                            let e = [CONFINE_STEP + step, errno as u8];
                            write(err_fd, e.as_ptr().cast(), 2);
                            _exit(127);
                        }
                    }
                    execve(path_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
                    let e = [3u8, errno() as u8];
                    write(err_fd, e.as_ptr().cast(), 2);
                    _exit(127);
                }
            };
            // The cgroup.procs descriptor is passed to the closure through a static so
            // the closure stays a plain function body after clone3 or fork.
            #[cfg(target_os = "linux")]
            CG_PROCS_FD.store(cg_procs_fd, std::sync::atomic::Ordering::SeqCst);

            let mut pid: i32 = -1;
            #[cfg(target_os = "linux")]
            if let Some(dirf) = cg_dir_file.as_ref().filter(|_| !place_fails) {
                // clone3(CLONE_INTO_CGROUP): bash is born inside the call's cgroup.
                let mut args = [0u64; 11];
                args[0] = 0x2_0000_0000; // CLONE_INTO_CGROUP
                args[4] = 17; // exit_signal = SIGCHLD
                args[10] = dirf.as_raw_fd() as u64;
                let r = unsafe { syscall(SYS_CLONE3, args.as_ptr() as c_long, (args.len() * 8) as c_long) };
                if r == 0 {
                    CG_PROCS_FD.store(-1, std::sync::atomic::Ordering::SeqCst);
                    child_body(false);
                } else if r > 0 {
                    pid = r as i32;
                }
            }
            if pid < 0 {
                let r = unsafe { fork() };
                if r == 0 {
                    child_body(true);
                }
                pid = r;
            }
            drop(ew);
            if pid < 0 {
                self.spawn_error = Some(format!("fork failed: errno {}", errno()));
                return;
            }
            // exec status: EOF = exec succeeded.
            let mut er = er;
            let mut b = [0u8; 2];
            if let Ok(2) = er.read(&mut b) {
                #[cfg(target_os = "linux")]
                if b[0] == 1 {
                    // The cgroup is only for cleanup: a shell the kernel will not move into it runs without
                    // one, tracked as when cgroups are unavailable, instead of failing the call.
                    let mut st = 0;
                    unsafe { waitpid(pid, &mut st, 0) };
                    if let Some(cg) = self.cg.take() {
                        let _ = fs::remove_dir(&cg.dir);
                    }
                    self.cgroup_on = false;
                    let why = std::io::Error::from_raw_os_error(b[1] as i32);
                    self.warnings.push(format!("WARN cgroup_unavailable text={}", hex(&format!("the shell could not be placed in the call's cgroup ({why}): the call's processes are tracked without it"))));
                    CG_PROCS_FD.store(-1, std::sync::atomic::Ordering::SeqCst);
                    drop((cg_dir_file, cg_procs_file));
                    return self.spawn(out_fd, stderr_fd);
                }
                let what = match b[0] {
                    1 => "could not place the shell in its cgroup",
                    2 => "could not change to the working directory",
                    4 => "could not apply the resource limits",
                    step if step > CONFINE_STEP => confine::Prepared::step(step - CONFINE_STEP),
                    _ => "could not execute the shell",
                };
                self.spawn_error = Some(format!("{what}: {}", std::io::Error::from_raw_os_error(b[1] as i32)));
                let mut st = 0;
                unsafe { waitpid(pid, &mut st, 0) };
                return;
            }
            self.bash = pid;
            self.group = pid;
            let st = stat_of(pid);
            self.bash_start = st.as_ref().map(|p| p.start).unwrap_or(0);
            let mut e = Entry {
                pid,
                ppid: self.me,
                pgid: pid,
                start: self.bash_start,
                pidfd: pidfd_open(pid),
                root: (pid, self.bash_start),
                unattributed: false,
                seen: true,
            };
            e.pgid = pid;
            self.entries.insert(pid, e);
        }

        fn main_loop(&mut self, listener: UnixListener) {
            let mut clients: Vec<Client> = Vec::new();
            let mut idle_since: Option<Instant> = None;
            let mut last_scan = Instant::now();
            loop {
                let mut fds: Vec<PollFd> = vec![PollFd { fd: listener.as_raw_fd(), events: POLLIN, revents: 0 }];
                // The place of each open pipe in `fds`.
                let mut place = Vec::new();
                for source in &self.sources {
                    place.push(source.open.then_some(fds.len()));
                    if source.open {
                        fds.push(PollFd { fd: source.file.as_raw_fd(), events: POLLIN, revents: 0 });
                    }
                }
                let base = fds.len();
                let polled = clients.len();
                for c in &clients {
                    fds.push(PollFd { fd: c.stream.as_raw_fd(), events: POLLIN, revents: 0 });
                }
                let tick = if self.bash_exit.is_none() && self.spawn_error.is_none() { 20 } else { 100 };
                unsafe { poll(fds.as_mut_ptr(), fds.len() as Nfds, tick) };
                if fds[0].revents & POLLIN != 0 {
                    if let Ok((s, _)) = listener.accept() {
                        let _ = s.set_write_timeout(Some(end_limits::REPLY_WRITE));
                        clients.push(Client { stream: s, buf: Vec::new(), waiting: false, dead: false });
                    }
                }
                // Tests only: the output stays in the pipe while the shell runs (see `drain_now`).
                let held = !self.call_done
                    && (test_switch!("ISH_SUPERVISOR_TEST_DRAIN_STALL_MS").is_some() || test_switch!("ISH_SUPERVISOR_TEST_DRAIN_FAILS").is_some());
                let mut sources = std::mem::take(&mut self.sources);
                for (i, source) in sources.iter_mut().enumerate() {
                    if held || !place[i].is_some_and(|at| fds[at].revents != 0) {
                        continue;
                    }
                    // What the pipe holds now (up to a bound, so requests and timers are still served).
                    let mut taken = 0;
                    while source.open && taken < READ_PER_TURN {
                        let mut buf = [0u8; 65536];
                        match source.file.read(&mut buf) {
                            Ok(0) => source.open = false,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => break,
                            Err(e) => {
                                self.output_unread(i, &e);
                                source.open = false;
                            }
                            Ok(n) => {
                                self.sink(i, &buf[..n]);
                                taken += n;
                            }
                        }
                        let mut more = [PollFd { fd: source.file.as_raw_fd(), events: POLLIN, revents: 0 }];
                        if unsafe { poll(more.as_mut_ptr(), 1 as Nfds, 0) } <= 0 || more[0].revents == 0 {
                            break;
                        }
                    }
                }
                self.sources = sources;
                for (i, c) in clients.iter_mut().enumerate().take(polled) {
                    if fds[base + i].revents != 0 {
                        let mut b = [0u8; 4096];
                        match c.stream.read(&mut b) {
                            Ok(0) | Err(_) => c.dead = true,
                            Ok(n) => c.buf.extend_from_slice(&b[..n]),
                        }
                        if c.buf.len() > super::MAX_REQUEST {
                            c.buf.clear();
                            c.dead = true;
                        }
                    }
                }
                // Handle complete request lines.
                let mut i = 0;
                while i < clients.len() {
                    while let Some(pos) = clients[i].buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = clients[i].buf.drain(..=pos).collect();
                        let line = String::from_utf8_lossy(&line).trim().to_string();
                        self.request(&line, &mut clients[i]);
                    }
                    i += 1;
                }
                self.reap();
                // The process table is read on the tick, not on every turn (output and requests wake the loop
                // far more often), and at once when the shell has just ended, so the jobs it leaves are seen.
                let finishing = (self.bash_exit.is_some() || self.spawn_error.is_some()) && !self.call_done;
                if finishing || last_scan.elapsed() >= Duration::from_millis(tick as u64) {
                    self.refresh();
                    last_scan = Instant::now();
                }
                self.timers();
                if self.bash_exit.is_some() || self.spawn_error.is_some() {
                    if !self.call_done {
                        self.maybe_finish_call();
                    }
                }
                if self.call_done {
                    for c in clients.iter_mut().filter(|c| c.waiting && !c.dead) {
                        let reply = self.done_reply();
                        self.send_listing(&mut c.stream, &reply);
                        c.waiting = false;
                        self.waited = true;
                    }
                }
                clients.retain(|c| !c.dead);
                // Exit: the call returned, nothing of it is alive, and ish has had its look.
                let alive = self.live_count() > 0;
                if self.call_done && !alive && !self.waiters(&clients) {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    // ish has been given the call's result and has seen every job's end (a late `WAIT` still gets
                    // its reply), or five seconds have passed.
                    let seen_all = self.waited && !self.jobs.iter().any(|j| j.dirty);
                    if (seen_all && since.elapsed() > Duration::from_millis(300)) || since.elapsed() > Duration::from_secs(5) {
                        break;
                    }
                } else {
                    idle_since = None;
                }
            }
        }

        fn waiters(&self, clients: &[Client]) -> bool {
            clients.iter().any(|c| c.waiting)
        }

        fn live_count(&self) -> usize {
            self.entries.values().filter(|e| e.seen).count()
        }

        fn sink(&mut self, stream: usize, data: &[u8]) {
            if !self.call_done {
                if let Some(f) = self.outs[stream].as_mut() {
                    slow_sink();
                    if let Err(e) = f.write_all(data) {
                        if !self.out_failed {
                            self.out_failed = true;
                            self.warnings.push(output_warning(self.a.outputs()[stream], &e));
                        }
                    }
                }
            } else {
                self.bg.write(data);
            }
        }

        /// The pipe of one of the call's outputs could not be read: what was still in it is lost, and said so.
        fn output_unread(&mut self, stream: usize, e: &std::io::Error) {
            if !self.call_done && !self.out_failed {
                self.out_failed = true;
                self.warnings.push(unread_warning(self.a.outputs()[stream], e));
            }
        }

        /// Takes into the call's output the bytes that were in the pipe when the shell's exit was seen; what
        /// the call's background processes write after that is theirs. Bounded by that count alone (as on
        /// Windows), so a background writer at pipe speed (`yes &`) cannot hold the call, and no part of the
        /// count is left behind however late the supervisor runs.
        fn drain_now(&mut self, stream: usize, source: &mut Source) {
            let Source { file: pr, open } = source;
            let mut queued: c_int = 0;
            let mut left = if unsafe { ioctl(pr.as_raw_fd(), FIONREAD, &mut queued as *mut c_int) } == 0 {
                queued.max(0) as usize
            } else {
                1 << 20 // the largest pipe buffer an unprivileged process can set
            };
            // Tests only (`ISH_SUPERVISOR_TEST_DRAIN_STALL_MS`): the supervisor is not scheduled for this long once
            // it has counted the call's bytes.
            if let Some(ms) = test_switch!("ISH_SUPERVISOR_TEST_DRAIN_STALL_MS").and_then(|v| v.to_str()?.parse().ok()) {
                std::thread::sleep(Duration::from_millis(ms));
            }
            // Tests only (`ISH_SUPERVISOR_TEST_DRAIN_FAILS`): a descriptor that cannot be read in place of the pipe.
            if test_switch!("ISH_SUPERVISOR_TEST_DRAIN_FAILS").is_some() {
                if let Ok(broken) = OpenOptions::new().write(true).open("/dev/null") {
                    *pr = broken;
                }
            }
            while left > 0 {
                let mut fds = [PollFd { fd: pr.as_raw_fd(), events: POLLIN, revents: 0 }];
                let r = unsafe { poll(fds.as_mut_ptr(), 1 as Nfds, 0) };
                if r == 0 {
                    break; // the pipe is empty (the count was an estimate)
                }
                let mut buf = [0u8; 65536];
                let want = left.min(buf.len());
                let read = match r {
                    1.. => pr.read(&mut buf[..want]),
                    _ => Err(std::io::Error::last_os_error()),
                };
                match read {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        self.output_unread(stream, &e);
                        *open = false;
                        break;
                    }
                    Ok(0) => {
                        *open = false;
                        break;
                    }
                    Ok(n) => {
                        self.sink(stream, &buf[..n]);
                        left -= n;
                    }
                }
            }
        }

        // ── reaping and scanning ──

        fn reap(&mut self) {
            loop {
                let mut st: c_int = 0;
                let p = unsafe { waitpid(-1, &mut st, WNOHANG) };
                if p <= 0 {
                    break;
                }
                let ex = decode_status(st);
                let start = self.entries.get(&p).map(|e| e.start);
                // (its pid may have been given to another process since it was reaped)
                if p == self.bash && self.bash_alive() {
                    self.bash_exit = Some(ex);
                }
                self.exits.insert(p, (start, ex));
                if let Some(mut e) = self.entries.remove(&p) {
                    e.close();
                    self.last_change = Instant::now();
                }
            }
            // A shell that is no longer in the process table (someone else reaped it: a `SIGCHLD` the supervisor
            // could not take back) has ended, with its status unknown; a missing status never holds the call.
            if self.bash_alive() {
                // Only a definite answer counts: a look that fails for another reason (no descriptor left,
                // `/proc` unreadable) says nothing about the shell.
                let seen = stat_of(self.bash);
                let gone = match &seen {
                    None => no_such_process(self.bash),
                    Some(p) => self.bash_start != 0 && p.start != self.bash_start,
                };
                match (seen.is_none() && !gone, self.blind_since) {
                    (true, None) => self.blind_since = Some(Instant::now()),
                    // Reported once, when it lasts.
                    (true, Some(since)) if !self.blind_reported && since.elapsed() >= Duration::from_millis(500) => {
                        self.blind_reported = true;
                        let text = "the job supervisor could not read the call's processes for a while: background jobs may be missing from the list";
                        self.warnings.push(format!("WARN tracking_incomplete text={}", hex(text)));
                    }
                    (true, Some(_)) => {}
                    (false, _) => self.blind_since = None,
                }
                if gone {
                    self.bash_exit = Some(Exit::default());
                    if let Some(mut e) = self.entries.remove(&self.bash) {
                        e.close();
                    }
                    self.last_change = Instant::now();
                }
            }
        }

        fn bash_alive(&self) -> bool {
            self.bash > 0 && self.bash_exit.is_none()
        }

        /// Processes of this call that exist now, from a fresh snapshot.
        fn tracked(&self, snap: &[Proc]) -> Vec<Proc> {
            let mut children: HashMap<i32, Vec<usize>> = HashMap::new();
            for (i, p) in snap.iter().enumerate() {
                children.entry(p.ppid).or_default().push(i);
            }
            let mut seen: HashSet<i32> = HashSet::new();
            let mut order: Vec<usize> = Vec::new();
            let mut stack: Vec<i32> = Vec::new();
            #[cfg(target_os = "linux")]
            {
                stack.push(self.me);
            }
            #[cfg(not(target_os = "linux"))]
            {
                if self.bash > 0 {
                    stack.push(self.bash);
                }
            }
            // Walk parent links downward; a process is always somewhere in this tree.
            let mut bfs = std::collections::VecDeque::from(stack);
            while let Some(parent) = bfs.pop_front() {
                if let Some(kids) = children.get(&parent) {
                    for &k in kids {
                        let p = &snap[k];
                        if p.pid != self.me && seen.insert(p.pid) {
                            order.push(k);
                            bfs.push_back(p.pid);
                        }
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                // macOS and others: session S members (reparented to PID 1 when their parent exits).
                for (i, p) in snap.iter().enumerate() {
                    if self.bash > 0 && p.sid == self.bash && p.pid != self.me && seen.insert(p.pid) {
                        order.push(i);
                    }
                }
                let mut j = 0;
                while j < order.len() {
                    let pid = snap[order[j]].pid;
                    if let Some(kids) = children.get(&pid) {
                        for &k in kids {
                            if snap[k].pid != self.me && seen.insert(snap[k].pid) {
                                order.push(k);
                            }
                        }
                    }
                    j += 1;
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(cg) = &self.cg {
                let by_pid: HashMap<i32, usize> = snap.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
                for pid in cg.procs() {
                    if let Some(&i) = by_pid.get(&pid) {
                        if snap[i].pid != self.me && seen.insert(pid) {
                            order.push(i);
                        }
                    }
                }
            }
            order.into_iter().map(|i| snap[i].clone()).filter(|p| p.state != 'Z' && p.state != 'X').collect()
        }

        fn refresh(&mut self) {
            if self.bash == 0 {
                return;
            }
            let snap = snapshot();
            SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if SNAPSHOT_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) {
                // Out of descriptors: keep what is known rather than concluding processes exited.
                return;
            }
            let tracked = self.tracked(&snap);
            let live: HashSet<i32> = tracked.iter().map(|p| p.pid).collect();
            // Parents before children, so a child inherits its parent's job.
            let mut ordered: Vec<Proc> = Vec::with_capacity(tracked.len());
            {
                let mut pending: Vec<Proc> = tracked;
                while !pending.is_empty() {
                    let ids: HashSet<i32> = pending.iter().map(|p| p.pid).collect();
                    let (ready, rest): (Vec<Proc>, Vec<Proc>) = pending.into_iter().partition(|p| !ids.contains(&p.ppid));
                    if ready.is_empty() {
                        ordered.extend(rest);
                        break;
                    }
                    ordered.extend(ready);
                    pending = rest;
                }
            }
            for p in &ordered {
                if let Some(e) = self.entries.get_mut(&p.pid) {
                    if e.start == p.start {
                        e.ppid = p.ppid;
                        e.pgid = p.pgid;
                        e.seen = true;
                        continue;
                    }
                    e.close();
                    self.entries.remove(&p.pid);
                }
                // First sight: open a pidfd, then re-read identity and confirm the process is still the same one.
                #[allow(unused_mut)]
                let mut pidfd = pidfd_open(p.pid);
                // The same process (same start time) may have been reparented since the scan, when its parent
                // exited: that is not a different process, and skipping it would leave its children attributed
                // to nobody. The job attribution below uses the parent seen by the scan.
                // Without a subreaper (macOS) a reparented process is only still the call's when it remains in
                // the call's session: one that has left it (setsid) is untracked, as documented.
                match stat_of(p.pid) {
                    Some(q) if q.start == p.start && (cfg!(target_os = "linux") || q.ppid == p.ppid || q.sid == self.bash) => {}
                    _ => {
                        if pidfd >= 0 {
                            unsafe { close(pidfd) };
                        }
                        continue;
                    }
                }
                #[cfg(target_os = "linux")]
                if pidfd >= 0
                    && unsafe { syscall(SYS_PIDFD_SEND_SIGNAL, pidfd as c_long, 0 as c_long, 0 as c_long, 0 as c_long) } != 0
                {
                    unsafe { close(pidfd) };
                    pidfd = -1;
                    continue;
                }
                // A direct child of the call's shell is always the root of its own job, even when the
                // shell itself is tracked: a job's exit status is its root's, never the shell's.
                let (root, unattributed) = match self.entries.get(&p.ppid) {
                    _ if p.ppid == self.bash && self.bash_alive() => ((p.pid, p.start), false),
                    Some(parent) => (parent.root, parent.unattributed),
                    None => ((p.pid, p.start), true),
                };
                self.entries.insert(
                    p.pid,
                    Entry { pid: p.pid, ppid: p.ppid, pgid: p.pgid, start: p.start, pidfd, root, unattributed, seen: true },
                );
                self.last_change = Instant::now();
            }
            let gone: Vec<i32> = self.entries.keys().copied().filter(|k| !live.contains(k)).collect();
            for k in gone {
                // Present before, absent now: exited (a reaped child is removed by reap()).
                if let Some(mut e) = self.entries.remove(&k) {
                    e.close();
                    self.last_change = Instant::now();
                }
            }
            // Jobs exist once the shell has returned.
            if self.call_done || (self.bash_exit.is_some() && self.job_creation_ready()) {
                self.update_jobs();
            }
        }

        fn job_creation_ready(&self) -> bool {
            // While a timeout is still ending the group, wait for the group to go first.
            !(self.timed_out || self.cancelled) || self.call_done
        }

        /// What a process shows as its command: its own command line. A process the shell forked that has
        /// not exec'd yet (a command between fork and exec) or never will (a `( … ) &` subshell) still carries the
        /// shell's command line; it shows the call's command instead, and `settled` is false so it is read again.
        /// `None` when the process's command line cannot be read.
        fn command_of(&self, pid: i32) -> Option<(String, bool)> {
            let now = os_cmdline(pid)?;
            let shell = self.a.command.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join(" ");
            if now == shell.trim() {
                Some((self.a.call_command.clone(), false))
            } else {
                Some((now, true))
            }
        }

        fn update_jobs(&mut self) {
            // A job whose root left the scan as a zombie must have its status collected before the job
            // is marked exited, or the exit is looked up before it is recorded.
            self.reap();
            let mut roots: Vec<((i32, u64), bool)> = Vec::new();
            for e in self.entries.values() {
                if e.pid == self.bash {
                    continue;
                }
                // A process still in the call's own group during a timeout is being ended, not a job.
                if (self.timed_out || self.cancelled) && !self.call_done && e.pgid == self.group {
                    continue;
                }
                if !roots.iter().any(|(k, _)| *k == e.root) {
                    roots.push((e.root, e.unattributed));
                }
            }
            let mut unsettled: Vec<i32> = Vec::new();
            for (key, un) in roots {
                if !self.jobs.iter().any(|j| j.key == key) {
                    let members: Vec<&Entry> = self.entries.values().filter(|e| e.root == key).collect();
                    let lead = members.iter().find(|e| e.pid == key.0).or_else(|| members.iter().min_by_key(|e| e.pid));
                    let Some(lead) = lead else { continue };
                    let (lead_pid, lead_pgid) = (lead.pid, lead.pgid);
                    let (cmd, settled) = self.command_of(lead_pid).unwrap_or_else(|| (self.a.call_command.clone(), true));
                    if !settled {
                        unsettled.push(self.next_job as i32);
                    }
                    let job = Job {
                        id: self.next_job,
                        key,
                        unattributed: un,
                        started_ms: now_ms(),
                        cmd,
                        display_pid: lead_pid,
                        pgid: lead_pgid,
                        exit: None,
                        exited: false,
                        signal_sent: None,
                        dirty: true,
                    };
                    self.next_job += 1;
                    self.jobs.push(job);
                }
            }
            // A new job is first reported with the command it runs, not the shell's: one still between fork and
            // exec gets a short while to exec before it is reported. A subshell that never execs keeps the call's
            // command; either way every later listing reads the command again.
            let settle_end = Instant::now() + end_limits::SETTLE;
            while !unsettled.is_empty() && Instant::now() < settle_end {
                std::thread::sleep(Duration::from_millis(2));
                unsettled.retain(|id| {
                    let Some(j) = self.jobs.iter().find(|j| j.id as i32 == *id) else { return false };
                    match self.command_of(j.display_pid) {
                        Some((_, false)) => true,
                        _ => false,
                    }
                });
            }
            let live_roots: HashSet<(i32, u64)> = self.entries.values().filter(|e| e.pid != self.bash).map(|e| e.root).collect();
            // The command follows the job's process (it may exec later, or exec again): read again until the job ends.
            let fresh: HashMap<u32, String> = self
                .jobs
                .iter()
                .filter(|j| !j.exited && self.entries.contains_key(&j.display_pid))
                .filter_map(|j| Some((j.id, self.command_of(j.display_pid)?.0)))
                .collect();
            let exits = &self.exits;
            let entries = &self.entries;
            for j in self.jobs.iter_mut().filter(|j| !j.exited) {
                if live_roots.contains(&j.key) {
                    if let Some(now) = fresh.get(&j.id).filter(|now| **now != j.cmd) {
                        j.cmd = now.clone();
                        j.dirty = true;
                    }
                    // Keep the shown pid on a live member.
                    if !entries.get(&j.display_pid).map(|e| e.root == j.key).unwrap_or(false) {
                        if let Some(m) = entries.values().filter(|e| e.root == j.key).min_by_key(|e| e.pid) {
                            j.display_pid = m.pid;
                        }
                    }
                } else {
                    j.exited = true;
                    j.dirty = true;
                    j.exit = exits.get(&j.key.0).filter(|(s, _)| s.map(|s| s == j.key.1).unwrap_or(true)).map(|(_, x)| *x);
                }
            }
        }

        // ── timeout / cancel ──

        fn timers(&mut self) {
            if self.bash_alive() && !self.timed_out && !self.cancelled && self.a.timeout_ms > 0 {
                if self.started.elapsed() >= Duration::from_millis(self.a.timeout_ms) {
                    self.timed_out = true;
                    self.begin_group_stop();
                }
            }
            if let Some(at) = self.kill_at {
                if !self.kill_sent && Instant::now() >= at {
                    self.kill_sent = true;
                    self.signal_group(SIGKILL);
                    self.group_deadline = Some(Instant::now() + Duration::from_secs(2));
                }
            }
            // Group members still alive after SIGTERM keep being signalled as they appear.
            if (self.timed_out || self.cancelled) && !self.call_done && self.kill_sent {
                self.signal_group(SIGKILL);
            }
        }

        fn begin_group_stop(&mut self) {
            self.signal_group(SIGTERM);
            self.kill_at = Some(Instant::now() + Duration::from_millis(self.a.term_grace_ms));
        }

        fn group_members(&self) -> Vec<&Entry> {
            self.entries.values().filter(|e| e.pgid == self.group).collect()
        }

        /// Group signals go out only while bash, the group leader, is an unreaped child (so G cannot be
        /// reused); afterwards every tracked member is signalled through its own identity.
        fn signal_group(&mut self, sig: c_int) {
            if self.bash_alive() {
                unsafe { killpg(self.group, sig) };
            }
            let members: Vec<(i32, String)> =
                self.group_members().into_iter().filter(|e| e.pid != self.bash).map(|e| (e.pid, self.command_of(e.pid).map(|c| c.0).unwrap_or_default())).collect();
            for (pid, cmd) in members {
                if let Some(e) = self.entries.get(&pid) {
                    if !self.bash_alive() {
                        e.signal(sig);
                    }
                }
                if !self.stopped.iter().any(|(p, _)| *p == pid) {
                    self.stopped.push((pid, cmd));
                }
            }
        }

        fn maybe_finish_call(&mut self) {
            if self.call_done {
                return;
            }
            if self.spawn_error.is_some() {
                self.finish_call();
                return;
            }
            let stopping = self.timed_out || self.cancelled;
            if stopping {
                let group_gone = self.group_members().into_iter().all(|e| e.pid == self.bash);
                let deadline_passed = self.group_deadline.map(|d| Instant::now() >= d).unwrap_or(false);
                if !(group_gone || deadline_passed) {
                    return;
                }
            }
            self.finish_call();
        }

        fn finish_call(&mut self) {
            // Everything bash wrote before it exited is part of the call's output, whichever way the call
            // comes to its end: what is still in the pipes is taken before the files are closed.
            let mut sources = std::mem::take(&mut self.sources);
            for (i, source) in sources.iter_mut().enumerate().filter(|(_, source)| source.open) {
                self.drain_now(i, source);
            }
            self.sources = sources;
            self.call_done = true;
            self.outs.fill_with(|| None); // the call's full-output files are closed and never change again
            self.last_change = Instant::now();
            self.update_jobs();
        }

        // ── control requests ──

        fn request(&mut self, line: &str, c: &mut Client) {
            let (cmd, arg) = match line.split_once(' ') {
                Some((a, b)) => (a, b.trim()),
                None => (line, ""),
            };
            let reply = match cmd {
                "WAIT" => {
                    if self.call_done {
                        self.waited = true;
                        self.done_reply()
                    } else {
                        c.waiting = true;
                        return;
                    }
                }
                "LIST" => {
                    // A listing reflects the processes now, not as of the last scan tick (which a
                    // loaded machine can delay).
                    self.reap();
                    self.refresh();
                    self.list_reply()
                }
                "CANCEL" => {
                    if self.bash_alive() && !self.timed_out && !self.cancelled {
                        self.cancelled = true;
                        self.begin_group_stop();
                    }
                    "OK\nEND\n".to_string()
                }
                "END" => self.end_job(arg),
                "ENDALL" => self.end_all(),
                "PING" => "OK\nEND\n".to_string(),
                _ => "ERR unknown request\nEND\n".to_string(),
            };
            self.send_listing(&mut c.stream, &reply);
        }

        fn job_lines(&mut self, clear_dirty: bool) -> String {
            let mut s = String::new();
            for j in self.jobs.iter_mut() {
                let mem: Vec<&Entry> = self.entries.values().filter(|e| e.root == j.key).collect();
                let members = mem.len();
                let procs = if mem.is_empty() {
                    "-".to_string()
                } else {
                    mem.iter().map(|e| format!("{}@{}", e.pid, e.start)).collect::<Vec<_>>().join(",")
                };
                // A job ish ended reports the kill, not what its first process gave: that one may have exited before the
                // others were killed, and only a subreaper (Linux) reaps it, so elsewhere its status is never seen.
                let ex = j.signal_sent.map(|s| Exit { code: None, signal: Some(s) }).or(j.exit).unwrap_or_default();
                let _ = writeln!(
                    s,
                    "JOB id={} pid={} pgid={} start={} state={} code={} signal={} unattributed={} members={} procs={} cmd={}",
                    j.id,
                    j.display_pid,
                    j.pgid,
                    j.started_ms,
                    if j.exited { "exited" } else { "running" },
                    opt(ex.shown_code()),
                    opt(ex.signal),
                    j.unattributed as u8,
                    members,
                    procs,
                    hex_command(&j.cmd)
                );
                if clear_dirty && j.dirty {
                    self.reported.push(j.id);
                }
            }
            s
        }

        /// Sends a reply that carries jobs' changes (`LIST`, `WAIT`): those jobs are no longer `dirty` only once
        /// it has been written (a client that has given up never gets it, so the change is still to be seen).
        fn send_listing(&mut self, stream: &mut UnixStream, reply: &str) {
            reply_delay();
            let written = stream.write_all(reply.as_bytes()).is_ok();
            for id in std::mem::take(&mut self.reported) {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id).filter(|_| written) {
                    j.dirty = false;
                }
            }
        }

        fn call_line(&self) -> String {
            let ex = self.bash_exit.unwrap_or_default();
            format!(
                "exit={} signal={} timed_out={} cancelled={} spawn_error={} bash_pid={} group={} tracking={} cgroup={} bash_exited={}",
                opt(ex.code),
                opt(ex.signal),
                self.timed_out as u8,
                self.cancelled as u8,
                self.spawn_error.as_deref().map(hex).unwrap_or_else(|| "-".into()),
                self.bash,
                self.group,
                self.tracking,
                self.cgroup_on as u8,
                self.bash_exit.is_some() as u8
            )
        }

        fn list_reply(&mut self) -> String {
            let mut s = format!("CALL state={} {}\n", if self.call_done { "done" } else { "running" }, self.call_line());
            s.push_str(&self.job_lines(true));
            s.push_str("END\n");
            s
        }

        fn done_reply(&mut self) -> String {
            let mut s = format!("DONE {}\n", self.call_line());
            for (pid, cmd) in &self.stopped {
                let _ = writeln!(s, "STOPPED pid={pid} cmd={}", hex_command(cmd));
            }
            for w in &self.warnings {
                let _ = writeln!(s, "{w}");
            }
            s.push_str(&self.job_lines(true));
            s.push_str("END\n");
            s
        }

        fn end_job(&mut self, arg: &str) -> String {
            let Ok(id) = arg.trim_start_matches("job-").parse::<u32>() else {
                return "ERR job_not_found\nEND\n".into();
            };
            let Some(job) = self.jobs.iter().find(|j| j.id == id) else {
                return "ERR job_not_found\nEND\n".into();
            };
            if job.exited {
                return "OK already_exited=1\nEND\n".into();
            }
            let key = job.key;
            if let Some(file) = test_switch!("ISH_SUPERVISOR_TEST_ID_REUSED") {
                self.reuse_id(key.0, Path::new(&file));
            }
            let set: Vec<i32> = self.entries.values().filter(|e| e.root == key).map(|e| e.pid).collect();
            let until = Instant::now() + end_limits::END_ALL_BUDGET;
            let left = self.stop_then_kill(set, false, until);
            // The job was ended by ish only when nothing of it is left; one that survives is still running.
            if left.is_empty() {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                    j.signal_sent = Some(SIGKILL);
                }
            }
            self.settle(Some(key), until);
            self.update_jobs();
            let mut s = String::from("OK signal=9\n");
            if !left.is_empty() {
                let _ = writeln!(s, "WARN cleanup_incomplete pids={}", join(&left));
            }
            s.push_str("END\n");
            s
        }

        /// Tests only (`ISH_SUPERVISOR_TEST_ID_REUSED` names a file that holds `<pid> <keep|drop>`), between
        /// recording a process and signalling it: the job's process `root` ends, and what was recorded of it now
        /// names `<pid>`, as when the OS has given that process its ID. `drop`: with no pidfd of the old process,
        /// as where there are none.
        fn reuse_id(&mut self, root: i32, file: &Path) {
            let told = fs::read_to_string(file).unwrap_or_default();
            let mut told = told.split_whitespace();
            let (Some(Ok(other)), Some(pidfd)) = (told.next().map(str::parse::<i32>), told.next()) else {
                return;
            };
            let Some(mut entry) = self.entries.remove(&root) else {
                return;
            };
            entry.signal(SIGKILL);
            while stat_of(root).is_some_and(|p| p.start == entry.start) {
                self.reap();
                std::thread::sleep(Duration::from_millis(2));
            }
            if pidfd == "drop" {
                entry.close();
            }
            entry.pid = other;
            self.entries.insert(other, entry);
            // The test reads that the switch was really made.
            let _ = fs::write(file, format!("switched {pidfd}\n"));
        }

        fn end_all(&mut self) -> String {
            self.ended_all = true;
            // Every wait below ends by this time: ish waits only so long for the answer.
            let until = Instant::now() + end_limits::END_ALL_BUDGET;
            let mut left: Vec<i32> = Vec::new();
            if self.ends_at_once() {
                // What has ended by itself is recorded first, with its own end.
                self.refresh();
                left = self.end_at_once(until);
                // Before the look that records the exits, as below: a job it found gone first would keep what
                // its first process gave.
                self.mark_ended(&left);
                self.refresh();
            }
            // Without a cgroup all of them; with one, those it does not hold (a shell that could not be placed in it).
            // What it holds and could not end is not tried again.
            // A process being made while its parent was stopped can show only after the kill (macOS calls the parent
            // stopped before its fork is done, and lists the child later): look again once the targets are gone, and
            // end what shows then, until a look finds nothing of the call. One whose signal failed is not tried again.
            loop {
                let set: Vec<i32> = self.entries.keys().copied().filter(|pid| !left.contains(pid)).collect();
                left.extend(self.stop_then_kill(set, left.is_empty(), until));
                // Before the look that would record its exit: only a job with nothing left was ended.
                self.mark_ended(&left);
                self.settle(None, until);
                let more = self.entries.keys().any(|pid| !left.contains(pid));
                if !more || Instant::now() >= until {
                    break;
                }
            }
            // What still shows when the time is up is reported, never taken for ended.
            left.extend(self.entries.keys().copied());
            left.sort_unstable();
            left.dedup();
            // Once more with all of them: a job with a process that showed only after it was marked is still running.
            self.mark_ended(&left);
            self.update_jobs();
            let mut s = String::from("OK signal=9\n");
            if !left.is_empty() {
                let w = format!("WARN cleanup_incomplete pids={}", join(&left));
                let _ = writeln!(s, "{w}");
                self.warnings.push(w);
            }
            s.push_str("END\n");
            s
        }

        /// Whether the call's processes can all be ended in one step: by its cgroup.
        fn ends_at_once(&self) -> bool {
            #[cfg(target_os = "linux")]
            if self.cg.is_some() {
                return true;
            }
            // Tests only (`ISH_SUPERVISOR_TEST_END_AT_ONCE`): the same order of events where there is no cgroup.
            test_switch!("ISH_SUPERVISOR_TEST_END_AT_ONCE").is_some()
        }

        /// Ends them in that step and waits until they are gone, not after `until`; returns those still there.
        fn end_at_once(&mut self, until: Instant) -> Vec<i32> {
            #[cfg(target_os = "linux")]
            if let Some(cg) = &self.cg {
                return if end_refused() { cg.procs() } else { cg.kill_all(until) };
            }
            // Only tests come here: a signal to each process seen stands for `cgroup.kill`.
            let mut left: Vec<i32> = self.entries.keys().copied().collect();
            for e in self.entries.values() {
                end_signal(e, SIGKILL);
            }
            let end = (Instant::now() + end_limits::GONE_WAIT).min(until);
            loop {
                self.reap();
                left.retain(|pid| stat_of(*pid).is_some());
                if left.is_empty() || Instant::now() >= end {
                    return left;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// The running jobs that have no process among `left` were ended by ish, and no other running job was.
        fn mark_ended(&mut self, left: &[i32]) {
            let survivors: Vec<(i32, u64)> = self.entries.values().filter(|e| left.contains(&e.pid)).map(|e| e.root).collect();
            mark_jobs(&mut self.jobs, &survivors);
        }

        /// Reap and rescan until the killed processes are gone (at most 1 s, and not after `until`): those of the job `root`, or
        /// every process of the call (`None`). Other jobs that keep running do not hold it up.
        fn settle(&mut self, root: Option<(i32, u64)>, until: Instant) {
            let end = (Instant::now() + end_limits::RECORD_WAIT).min(until);
            loop {
                self.reap();
                self.refresh();
                let gone = match root {
                    Some(root) => !self.entries.values().any(|e| e.root == root),
                    None => self.entries.is_empty(),
                };
                if gone || Instant::now() >= end {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if self.bash_exit.is_some() && !self.call_done {
                self.finish_call();
            }
        }

        /// Stop-before-kill, so nothing can fork in between: SIGSTOP every process of the set, wait until each is
        /// stopped or gone, rescan for descendants and stop those too; the set is stable when every member is
        /// confirmed and a rescan finds nothing new (at most 10 rounds, 2 s in all); then SIGKILL all of them.
        /// No wait here goes past `until`.
        /// `adopt_all` also takes every process the supervisor has seen (end-all).
        fn stop_then_kill(&mut self, initial: Vec<i32>, adopt_all: bool, until: Instant) -> Vec<i32> {
            let now = Instant::now();
            let deadline = (now + end_limits::STOP_WAIT).min(until.checked_sub(end_limits::KILL_RESERVE).unwrap_or(now));
            let mut set: Vec<i32> = initial;
            let mut incomplete: Vec<i32> = Vec::new();
            let mut stable = false;
            for _ in 0..10 {
                if Instant::now() >= deadline {
                    break;
                }
                for pid in &set {
                    if let Some(e) = self.entries.get(pid) {
                        end_signal(e, SIGSTOP);
                    }
                }
                // Confirm: state T (or Z / absent) for every member.
                let mut unconfirmed: Vec<i32>;
                loop {
                    self.reap();
                    unconfirmed = set
                        .iter()
                        .copied()
                        .filter(|pid| match stat_of(*pid) {
                            Some(p) => !(p.state == 'T' || p.state == 't' || p.state == 'Z' || p.state == 'X') && self.entries.contains_key(pid),
                            None => false,
                        })
                        .collect();
                    if unconfirmed.is_empty() || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                // Rescan for descendants (and, for end-all, anything else the call owns).
                self.refresh();
                let mut added = false;
                let mut parents: HashSet<i32> = set.iter().copied().collect();
                let mut grew = true;
                while grew {
                    grew = false;
                    let more: Vec<i32> = self
                        .entries
                        .values()
                        .filter(|e| !parents.contains(&e.pid) && (adopt_all || parents.contains(&e.ppid)))
                        .map(|e| e.pid)
                        .collect();
                    for pid in more {
                        parents.insert(pid);
                        set.push(pid);
                        added = true;
                        grew = true;
                    }
                }
                incomplete = unconfirmed;
                if !added && incomplete.is_empty() {
                    stable = true;
                    break;
                }
            }
            if !stable {
                // Never stable: kill as found and report what could not be confirmed.
                self.refresh();
                for e in self.entries.values() {
                    if !set.contains(&e.pid) && (adopt_all || set.contains(&e.ppid)) {
                        incomplete.push(e.pid);
                    }
                }
            }
            set.extend(incomplete);
            set.sort_unstable();
            set.dedup();
            // SIGKILL every target, remembering each by identity and whether its signal was sent.
            let targets: Vec<(i32, u64, bool)> = set
                .iter()
                .filter_map(|pid| self.entries.get(pid).map(|e| (e.pid, e.start, end_signal(e, SIGKILL))))
                .collect();
            // Whether or not the set was stable, report exactly the targets still there after the kill: wait (at
            // most 2 s) for the ones signalled to go; one whose signal failed and that is still there survives.
            let deadline = (Instant::now() + end_limits::GONE_WAIT).min(until);
            loop {
                self.reap();
                let snap = snapshot();
                // A look that could not read the whole process table proves nothing gone.
                let incomplete = SNAPSHOT_INCOMPLETE.load(std::sync::atomic::Ordering::SeqCst) || incomplete_after_kill();
                let alive = |pid: i32, start: u64| incomplete || snap.iter().any(|q| q.pid == pid && q.start == start && q.state != 'Z' && q.state != 'X');
                let dying = targets.iter().any(|&(pid, start, sent)| sent && alive(pid, start));
                if !dying || Instant::now() >= deadline {
                    return targets.iter().filter(|&&(pid, start, _)| alive(pid, start)).map(|&(pid, _, _)| pid).collect();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// A signal sent to end a job (`END`, `ENDALL`): `false` when it was not sent. With
    /// `ISH_SUPERVISOR_TEST_END_REFUSED` set (tests) nothing is sent, as when ending the processes is not
    /// permitted.
    fn end_signal(e: &Entry, sig: c_int) -> bool {
        !end_refused() && e.signal(sig)
    }

    /// Tests only (`ISH_SUPERVISOR_TEST_INCOMPLETE_AFTER_KILL`): every look at the processes after a kill reads
    /// as incomplete, as when the supervisor is out of descriptors.
    fn incomplete_after_kill() -> bool {
        static SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SET.get_or_init(|| test_switch!("ISH_SUPERVISOR_TEST_INCOMPLETE_AFTER_KILL").is_some())
    }

    fn join(v: &[i32]) -> String {
        v.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",")
    }

    static CG_PROCS_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
    fn cg_procs_fd_value() -> i32 {
        CG_PROCS_FD.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn unused(_: &Path) {}

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        use super::Cgroup;
        use std::time::Duration;

        #[test]
        fn only_this_users_old_and_empty_cgroup_folders_are_removed() {
            let old = Some(Duration::from_secs(7200));
            assert!(Cgroup::left_behind(1000, 1000, old, Some("\n")));
            assert!(!Cgroup::left_behind(0, 1000, old, Some("")), "another user's");
            assert!(!Cgroup::left_behind(1000, 1000, Some(Duration::from_secs(5)), Some("")), "just made");
            assert!(!Cgroup::left_behind(1000, 1000, None, Some("")), "of unknown age");
            assert!(!Cgroup::left_behind(1000, 1000, old, Some("4242\n")), "with a process");
            assert!(!Cgroup::left_behind(1000, 1000, old, None), "that cannot be read");
        }
    }
}

// ──────────────────────────────── Windows ────────────────────────────────

// Apart from the system calls, so that it is tested on every system.
#[cfg(any(windows, test))]
mod cmdline;
#[cfg(any(windows, test))]
mod lineage;
#[cfg(any(windows, test))]
mod wait;

#[cfg(windows)]
#[path = "../src/jobs/job_object.rs"]
mod job_object;

#[cfg(windows)]
#[path = "../src/jobs/runtime_hold.rs"]
mod runtime_hold;

#[cfg(windows)]
mod win {
    use super::cmdline::command_line;
    use super::lineage::Lineage;
    use super::wait::until_answered_or_gone;
    use super::job_object::{in_job, pids, set_limits, AssignProcessToJobObject, CreateJobObjectW, ExtendedLimits, SetInformationJobObject, TerminateJobObject};
    use super::runtime_hold::{beside_runtime, ending, hold, is_msys, Held};
    use super::*;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};

    type Handle = *mut c_void;
    /// What an ended job reports as its signal, as on Unix: ish ended it by force.
    const SIGKILL: i32 = 9;
    const INVALID: Handle = -1isize as Handle;

    #[repr(C)]
    struct SecurityAttributes {
        len: u32,
        desc: *mut c_void,
        inherit: i32,
    }
    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        xs: u32,
        ys: u32,
        xc: u32,
        yc: u32,
        fill: u32,
        flags: u32,
        show: u16,
        res2: u16,
        res3: *mut u8,
        stdin: Handle,
        stdout: Handle,
        stderr: Handle,
    }
    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        pid: u32,
        tid: u32,
    }
    #[repr(C)]
    struct FileTime {
        lo: u32,
        hi: u32,
    }
    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        pri: i32,
        flags: u32,
        exe: [u16; 260],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(h: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateIoCompletionPort(file: Handle, port: Handle, key: usize, threads: u32) -> Handle;
        fn PostQueuedCompletionStatus(port: Handle, bytes: u32, key: usize, ov: *mut c_void) -> i32;
        fn GetQueuedCompletionStatus(port: Handle, bytes: *mut u32, key: *mut usize, ov: *mut *mut c_void, ms: u32) -> i32;
        fn QueryFullProcessImageNameW(h: Handle, flags: u32, name: *mut u16, len: *mut u32) -> i32;
        fn GetLastError() -> u32;
        fn CreateProcessW(
            app: *const u16,
            cmd: *mut u16,
            pa: *mut SecurityAttributes,
            ta: *mut SecurityAttributes,
            inherit: i32,
            flags: u32,
            env: *mut c_void,
            cwd: *const u16,
            si: *mut StartupInfoW,
            pi: *mut ProcessInformation,
        ) -> i32;
        fn ResumeThread(t: Handle) -> u32;
        fn CloseHandle(h: Handle) -> i32;
        fn CreatePipe(r: *mut Handle, w: *mut Handle, a: *mut SecurityAttributes, size: u32) -> i32;
        fn ReadFile(h: Handle, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> i32;
        fn WriteFile(h: Handle, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> i32;
        fn CreateNamedPipeW(name: *const u16, open: u32, mode: u32, max: u32, out: u32, inb: u32, to: u32, sa: *mut SecurityAttributes) -> Handle;
        fn ConnectNamedPipe(h: Handle, ov: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h: Handle) -> i32;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(h: Handle, code: u32) -> i32;
        fn GetProcessTimes(h: Handle, c: *mut FileTime, e: *mut FileTime, k: *mut FileTime, u: *mut FileTime) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(s: Handle, e: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(s: Handle, e: *mut ProcessEntry32W) -> i32;
        fn GetStdHandle(n: u32) -> Handle;
        fn SetStdHandle(n: u32, h: Handle) -> i32;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
        fn PeekNamedPipe(h: Handle, buf: *mut u8, n: u32, read: *mut u32, avail: *mut u32, left: *mut u32) -> i32;
        fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
        fn UpdateProcThreadAttribute(list: *mut c_void, flags: u32, attr: usize, value: *mut c_void, size: usize, prev: *mut c_void, ret: *mut usize) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut SecurityAttributes, disp: u32, flags: u32, tmpl: Handle) -> Handle;
        fn LocalFree(p: *mut c_void) -> *mut c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(s: *const u16, rev: u32, sd: *mut *mut c_void, len: *mut u32) -> i32;
    }

    /// The call's limits as Job Object limits, each on every process of the call as the Unix limits are
    /// (`RLIMIT_CPU`, `RLIMIT_AS`): the CPU time a process may use, in 100 ns units
    /// (`JOB_OBJECT_LIMIT_PROCESS_TIME`), and the memory it may commit (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`).
    /// `None` when neither is asked for.
    fn job_limits(cpu_seconds: u64, memory_bytes: u64) -> Option<ExtendedLimits> {
        if cpu_seconds == 0 && memory_bytes == 0 {
            return None;
        }
        let mut limits = ExtendedLimits::default();
        if cpu_seconds > 0 {
            limits.limit_flags |= 0x2;
            limits.per_process_user_time = cpu_seconds.saturating_mul(10_000_000).min(i64::MAX as u64) as i64;
        }
        if memory_bytes > 0 {
            limits.limit_flags |= 0x100;
            limits.process_memory = memory_bytes.min(usize::MAX as u64) as usize;
        }
        Some(limits)
    }

    /// Whether a process that has spent `kernel` and `user` CPU time (100 ns units) is over a limit of
    /// `cpu_seconds`: the limit is on both together, as `RLIMIT_CPU` is.
    fn over_cpu_limit(kernel: u64, user: u64, cpu_seconds: u64) -> bool {
        cpu_seconds > 0 && kernel.saturating_add(user) >= cpu_seconds.saturating_mul(10_000_000)
    }

    /// Ends each process of the call's Job Object that has used more CPU time than the call's limit, the time in
    /// the kernel included: the Job Object's own limit counts user-mode time only, where the Unix limit counts
    /// both. The process ends as one the Job Object ended (exit code 1816, out of quota).
    fn end_over_cpu_limit(job: Handle, cpu_seconds: u64) {
        for pid in job_pids(job).unwrap_or_default() {
            unsafe {
                let h = OpenProcess(0x0001 | 0x1000, 0, pid); // TERMINATE | QUERY_LIMITED_INFORMATION
                if h.is_null() {
                    continue;
                }
                // The process behind the handle is the job's (not one that took the id since the list was read).
                let (mut created, mut exited) = (FileTime { lo: 0, hi: 0 }, FileTime { lo: 0, hi: 0 });
                let (mut kernel, mut user) = (FileTime { lo: 0, hi: 0 }, FileTime { lo: 0, hi: 0 });
                let units = |t: &FileTime| ((t.hi as u64) << 32) | t.lo as u64;
                if in_job(h, job)
                    && GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0
                    && over_cpu_limit(units(&kernel), units(&user), cpu_seconds)
                {
                    TerminateProcess(h, 1816);
                }
                CloseHandle(h);
            }
        }
    }

    /// Sets the call's limits on its Job Object, before the shell joins it; the error when Windows refuses them.
    /// Tests only (`ISH_SUPERVISOR_TEST_LIMITS_REFUSED`): refused, as access denied. Tests only
    /// (`ISH_SUPERVISOR_TEST_JOB_CPU_LIMIT_OFF`): the Job Object gets no CPU limit, so only the supervisor's own
    /// check (`end_over_cpu_limit`) holds a process to it.
    fn apply_job_limits(job: Handle, cpu_seconds: u64, memory_bytes: u64) -> Option<std::io::Error> {
        let cpu_seconds = if test_switch!("ISH_SUPERVISOR_TEST_JOB_CPU_LIMIT_OFF").is_some() { 0 } else { cpu_seconds };
        let mut limits = job_limits(cpu_seconds, memory_bytes)?;
        if test_switch!("ISH_SUPERVISOR_TEST_LIMITS_REFUSED").is_some() {
            return Some(std::io::Error::from_raw_os_error(5));
        }
        (!set_limits(job, &mut limits)).then(std::io::Error::last_os_error)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The shell's environment: the supervisor's own without its `ISH_SUPERVISOR_*` settings (as on Unix), as a
    /// Windows environment block (sorted by name, case ignored, each `name=value` ended by a NUL, then a NUL).
    fn shell_environment() -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> =
            std::env::vars_os().filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("ISH_SUPERVISOR_")).collect();
        vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
        let mut block = Vec::new();
        for (k, v) in vars {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    fn wide_os(s: &std::ffi::OsStr) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn creation_time(h: Handle) -> u64 {
        let mut c = FileTime { lo: 0, hi: 0 };
        let mut o = [FileTime { lo: 0, hi: 0 }, FileTime { lo: 0, hi: 0 }, FileTime { lo: 0, hi: 0 }];
        unsafe { GetProcessTimes(h, &mut c, &mut o[0], &mut o[1], &mut o[2]) };
        ((c.hi as u64) << 32) | c.lo as u64
    }

    #[derive(Clone)]
    struct Proc {
        pid: u32,
        start: u64,
        parent: u32,
        /// Lower-cased image file name.
        name: String,
    }

    /// Console hosts the system starts for the shell's console: part of the call's Job Object, but
    /// never something the shell left running.
    fn is_system_helper(p: &Proc) -> bool {
        p.name == "conhost.exe" || p.name == "openconsole.exe"
    }

    /// The process ids the call's Job Object lists now, all of them. `None`: unknown, not empty.
    fn job_pids(job: Handle) -> Option<Vec<u32>> {
        // Tests only: a smaller first list (`ISH_SUPERVISOR_TEST_PID_LIST_CAPACITY`), so a job outgrows it.
        let capacity = test_switch!("ISH_SUPERVISOR_TEST_PID_LIST_CAPACITY").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(4096).max(1);
        let mut ids = pids(job, capacity)?;
        // Tests only: a process outside the job whose id the list carries (`ISH_SUPERVISOR_TEST_FOREIGN_PID`), as
        // when a job's process exits and Windows gives its id to another process before the supervisor opens it.
        if let Some(pid) = test_switch!("ISH_SUPERVISOR_TEST_FOREIGN_PID").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()) {
            ids.push(pid);
        }
        (!job_query_fails()).then_some(ids)
    }

    /// How long the supervisor waits between two looks at the call's processes while the shell runs: 10 ms.
    /// Tests only: longer (`ISH_SUPERVISOR_TEST_LOOK_INTERVAL_MS`), so short-lived processes come and go
    /// between two looks.
    fn look_interval() -> Duration {
        Duration::from_millis(test_switch!("ISH_SUPERVISOR_TEST_LOOK_INTERVAL_MS").and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(10))
    }

    /// What the call's Job Object lists now.
    struct Listing {
        /// Its processes, each with its parent id (Toolhelp snapshot) and creation time.
        procs: Vec<Proc>,
        /// Ids it lists of processes this supervisor may not open (access denied): they run, but nothing can be
        /// read about them or done to them.
        denied: Vec<u32>,
        /// Whether the list could be read at all.
        read: bool,
    }

    /// Processes of the call's Job Object (`Listing::procs`). Each id the job lists is opened and kept only when
    /// the process behind the handle is in the job: an id freed and given to another process in between is not
    /// taken for a member.
    fn job_members(job: Handle) -> Vec<Proc> {
        job_listing(job).procs
    }

    fn job_listing(job: Handle) -> Listing {
        let Some(ids) = job_pids(job) else {
            return Listing { procs: Vec::new(), denied: Vec::new(), read: false };
        };
        let mut parents: HashMap<u32, u32> = HashMap::new();
        let mut names: HashMap<u32, String> = HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(2, 0);
            if snap != INVALID {
                let mut e: ProcessEntry32W = std::mem::zeroed();
                e.size = std::mem::size_of::<ProcessEntry32W>() as u32;
                let mut ok = Process32FirstW(snap, &mut e);
                while ok != 0 {
                    parents.insert(e.pid, e.parent);
                    let len = e.exe.iter().position(|c| *c == 0).unwrap_or(e.exe.len());
                    names.insert(e.pid, String::from_utf16_lossy(&e.exe[..len]).to_lowercase());
                    ok = Process32NextW(snap, &mut e);
                }
                CloseHandle(snap);
            }
        }
        let mut denied = Vec::new();
        let procs = ids
            .into_iter()
            .filter_map(|pid| unsafe {
                let name = names.get(&pid).cloned().unwrap_or_default();
                if open_denied(&name) {
                    denied.push(pid);
                    return None;
                }
                let h = OpenProcess(0x1000, 0, pid); // QUERY_LIMITED_INFORMATION
                if h.is_null() {
                    // ERROR_ACCESS_DENIED: the process is there.
                    if GetLastError() == 5 {
                        denied.push(pid);
                    }
                    return None;
                }
                let member = in_job(h, job);
                let start = creation_time(h);
                CloseHandle(h);
                member.then(|| Proc { pid, start, parent: parents.get(&pid).copied().unwrap_or(0), name: names.get(&pid).cloned().unwrap_or_default() })
            })
            .collect();
        Listing { procs, denied, read: true }
    }

    /// A process's command line as Windows holds it (`ProcessCommandLineInformation`, through a handle with query
    /// rights only; Windows 8.1 and later, which every supported Rust target is). `None` when it cannot be read.
    fn handle_cmdline(h: Handle) -> Option<String> {
        #[repr(C)]
        struct UnicodeString {
            len: u16,
            max: u16,
            buf: *const u16,
        }
        let mut buf: Vec<u64> = vec![0; 1024];
        unsafe {
            loop {
                let mut need: u32 = 0;
                let status = NtQueryInformationProcess(h, 60, buf.as_mut_ptr() as *mut c_void, (buf.len() * 8) as u32, &mut need) as u32;
                if status == 0 {
                    break;
                }
                // STATUS_INFO_LENGTH_MISMATCH / BUFFER_OVERFLOW / BUFFER_TOO_SMALL: grow once to what it asks for.
                if matches!(status, 0xC000_0004 | 0x8000_0005 | 0xC000_0023) && need as usize > buf.len() * 8 && need < (1 << 20) {
                    buf = vec![0; need as usize / 8 + 1];
                    continue;
                }
                return None;
            }
            let us = &*(buf.as_ptr() as *const UnicodeString);
            if us.buf.is_null() || us.len == 0 {
                return None;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(us.buf, us.len as usize / 2));
            Some(text.trim().to_string()).filter(|t| !t.is_empty())
        }
    }

    fn os_cmdline(pid: u32) -> Option<String> {
        unsafe {
            let h = OpenProcess(0x1000, 0, pid); // QUERY_LIMITED_INFORMATION
            if h.is_null() {
                return None;
            }
            let r = handle_cmdline(h);
            CloseHandle(h);
            r
        }
    }

    /// A Windows command line as a job shows it: the program as its file name without `.exe`, then the
    /// arguments as Windows holds them (`"C:\…\usr\bin\sleep.exe" 30` shows as `sleep 30`, what Linux and
    /// macOS show for `sleep 30 &`). What remains different: MSYS converts arguments for native programs
    /// (`/tmp/x` reaches them as `C:/…/Temp/x`) and quotes ones with spaces the Windows way.
    fn shown_line(raw: &str) -> String {
        let raw = raw.trim_start();
        let (prog, rest) = if let Some(r) = raw.strip_prefix('"') {
            match r.find('"') {
                Some(i) => (&r[..i], &r[i + 1..]),
                None => (r, ""),
            }
        } else {
            match raw.find(char::is_whitespace) {
                Some(i) => (&raw[..i], &raw[i..]),
                None => (raw, ""),
            }
        };
        let name = prog.rsplit(['\\', '/']).next().unwrap_or(prog);
        let name = match name.len().checked_sub(4).and_then(|cut| Some((name.get(..cut)?, name.get(cut..)?))) {
            Some((stem, ext)) if !stem.is_empty() && ext.eq_ignore_ascii_case(".exe") => stem,
            _ => name,
        };
        let rest = rest.trim();
        if rest.is_empty() {
            name.to_string()
        } else {
            format!("{name} {rest}")
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{job_limits, over_cpu_limit, shown_line, ExtendedLimits};

        /// The CPU limit is on kernel and user time together (the Job Object's own counts user time only).
        #[test]
        fn the_cpu_limit_counts_the_time_in_the_kernel_too() {
            const SECOND: u64 = 10_000_000;
            assert!(!over_cpu_limit(SECOND, SECOND - 1, 2));
            assert!(over_cpu_limit(SECOND, SECOND, 2));
            assert!(over_cpu_limit(2 * SECOND, 0, 2));
            assert!(over_cpu_limit(0, 2 * SECOND, 2));
            assert!(!over_cpu_limit(u64::MAX, u64::MAX, 0), "no limit");
            assert!(over_cpu_limit(u64::MAX, 1, 2));
            assert!(!over_cpu_limit(SECOND, SECOND, u64::MAX));
        }

        #[test]
        fn the_calls_limits_are_each_process_limits_of_the_job_object() {
            assert!(job_limits(0, 0).is_none());
            let cpu = job_limits(3, 0).unwrap();
            assert_eq!((cpu.limit_flags, cpu.per_process_user_time, cpu.process_memory), (0x2, 30_000_000, 0));
            let memory = job_limits(0, 1 << 30).unwrap();
            assert_eq!((memory.limit_flags, memory.per_process_user_time, memory.process_memory), (0x100, 0, 1 << 30));
            assert_eq!(job_limits(1, 1).unwrap().limit_flags, 0x102);
            assert_eq!(job_limits(u64::MAX, 0).unwrap().per_process_user_time, i64::MAX);
            #[cfg(target_pointer_width = "64")]
            assert_eq!(std::mem::size_of::<ExtendedLimits>(), 144);
        }

        #[test]
        fn a_program_name_that_is_not_ascii_is_shown_whole() {
            assert_eq!(shown_line("ツール 5"), "ツール 5");
            assert_eq!(shown_line(r"C:\Users\田中\ツール"), "ツール");
            assert_eq!(shown_line(r#""C:\Users\田中\ツール.exe" -x"#), "ツール -x");
            assert_eq!(shown_line(r#""C:\msys\usr\bin\sleep.exe" 30"#), "sleep 30");
            assert_eq!(shown_line(".exe"), ".exe");
        }
    }

    /// What a job shows as its command (the same rule as on Linux and macOS): the command line of the job's
    /// process (its first process while that runs, else its earliest live one: an MSYS `exec` continues the job
    /// in a new Windows process). With MSYS2's runtime the forked shell process stays alive in front of a
    /// program it exec'd, so such a job keeps showing the typed command (Git for Windows' runtime lets it go). One the shell forked that has not exec'd (or never will, a `( … ) &`
    /// subshell) still carries the shell's command line and shows the typed command; `settled` is false then.
    /// `None` when the command line cannot be read (the caller keeps what it showed; never "gone").
    ///
    /// The shell's own processes are recognised by their program's file name, not the whole line: how an MSYS
    /// runtime fills in a forked child's Windows command line differs between runtimes, and Git for Windows'
    /// `bin\bash.exe` is a launcher whose shell is `usr\bin\bash.exe`.
    fn job_command(shell_line: Option<&str>, typed: &str, pid: u32) -> Option<(String, bool)> {
        let raw = os_cmdline(pid)?;
        match shell_line {
            Some(line) if !program_name(line).eq_ignore_ascii_case(program_name(&raw)) => Some((shown_line(&raw), true)),
            _ => Some((typed.to_string(), false)),
        }
    }

    /// The file name of a Windows command line's program, without quotes or folder.
    fn program_name(line: &str) -> &str {
        let line = line.trim_start();
        let prog = match line.strip_prefix('"') {
            Some(r) => r.split('"').next().unwrap_or(r),
            None => line.split(char::is_whitespace).next().unwrap_or(line),
        };
        prog.rsplit(['\\', '/']).next().unwrap_or(prog)
    }

    /// The process a job's command is read from: its first process while that runs, else its earliest live one.
    fn command_source(root: (u32, u64), members: &[&Proc]) -> Option<u32> {
        members.iter().find(|p| (p.pid, p.start) == root).or_else(|| members.iter().min_by_key(|p| p.start)).map(|p| p.pid)
    }

    struct JobRec {
        id: u32,
        pid: u32,
        start: u64,
        started_ms: u64,
        exited: bool,
        code: Option<i32>,
        signal: Option<i32>,
        cmd: String,
        dirty: bool,
    }

    /// One of the call's output pipes.
    struct Stream {
        out: Option<File>,
        path: PathBuf,
        /// The reader has passed everything the shell wrote before it ended: later output is background output.
        closed: bool,
        /// Bytes the reader has taken from the pipe so far.
        consumed: u64,
        /// How many bytes of the pipe belong to the call: set by the reader when it first sees `exited` (what
        /// it had taken plus what was waiting in the pipe), the same cut as the Unix supervisor's drain.
        cutoff: Option<u64>,
    }

    impl Stream {
        fn close(&mut self) {
            self.out = None;
            self.closed = true;
        }
    }

    struct State {
        job: usize, // Job Object handle
        call_done: bool,
        timed_out: bool,
        cancelled: bool,
        exit: Option<i32>,
        spawn_error: Option<String>,
        bash_pid: u32,
        /// The file name of the shell the supervisor starts, when that is a wrapper of the real one, and the
        /// real one once it has been seen (`is_shell`).
        wrapper: Option<String>,
        wrapped: Option<(u32, u64)>,
        /// The shell's program.
        shell: PathBuf,
        stopped: Vec<(u32, String)>,
        jobs: Vec<JobRec>,
        /// Each process of the call's Job Object with the job root it descends from (remembered after the parent
        /// has exited).
        lineage: Lineage,
        /// What the Job Object announced and `observe` has not taken in yet (`announce`).
        announced: Announced,
        /// Jobs whose change the listing being made carries: no longer `dirty` once its reply has been written.
        reported: Vec<u32>,
        warnings: Vec<String>,
        cmd: String,
        /// The call's output pipes: one, or one for stdout and one for stderr.
        streams: Vec<Stream>,
        /// The call's output file could not be opened or written; reported once, as a warning.
        out_failed: bool,
        /// The shell has ended.
        exited: bool,
        /// ish has been given the call's result (the reply to `WAIT`).
        waited: bool,
        bg: BgSink,
        ended_all: bool,
        /// The shell's own Windows command line, read through its handle once it has started. A process the
        /// shell forked carries it until it execs (MSYS copies it into the child), like `/proc/<pid>/cmdline`.
        shell_line: Option<String>,
    }

    fn state_line(s: &State) -> String {
        format!(
            "exit={} signal=- timed_out={} cancelled={} spawn_error={} bash_pid={} group={} tracking=job_object cgroup=0 bash_exited={}",
            opt(s.exit),
            s.timed_out as u8,
            s.cancelled as u8,
            s.spawn_error.as_deref().map(hex).unwrap_or_else(|| "-".into()),
            s.bash_pid,
            s.bash_pid,
            s.exit.is_some() as u8
        )
    }

    /// A process that entered the call's Job Object, as read from the process itself when the Job Object
    /// announced it. `None` when it could not be read (it had already gone).
    struct Seen {
        pid: u32,
        known: Option<Proc>,
        /// Its image's full path; empty when unknown.
        image: PathBuf,
    }

    /// Before the call's processes `live` are ended: holds another shell while the call's own may still be
    /// starting (see `runtime_hold`). It has started once it has written something or runs another program;
    /// one that was never run (`bash_pid` 0) needs nothing.
    fn hold_while_starting(s: &State, live: &[Proc]) -> Option<Held> {
        let own = s.shell.file_name()?.to_string_lossy().to_lowercase();
        let started = s.bash_pid == 0 || s.exited || s.streams.iter().any(|stream| stream.consumed > 0) || live.iter().any(|p| !p.name.is_empty() && p.name != own && !is_system_helper(p));
        (!started).then(|| hold(&s.shell))
    }

    /// Ends every process of the call (a timeout, a cancel) and records which, besides the shell, those were.
    fn stop_call(s: &mut State) {
        let _held = hold_while_starting(s, &job_members(s.job as Handle));
        let live = job_members(s.job as Handle);
        observe(s, &live);
        s.stopped = live
            .iter()
            .filter(|p| !is_shell(s, p) && !is_system_helper(p))
            .map(|p| (p.pid, job_command(s.shell_line.as_deref(), &s.cmd, p.pid).map(|c| c.0).unwrap_or_default()))
            .collect();
        ending();
        // Tests only: the kill ends nothing, as when the system refuses it.
        if test_switch!("ISH_SUPERVISOR_TEST_STOP_REFUSED").is_none() {
            unsafe { TerminateJobObject(s.job as Handle, 1) };
        }
    }

    /// Whether `p` is the call's shell: the process the supervisor started or, when that is a wrapper (Git's
    /// `bin\bash.exe`, which sets the environment up and runs `usr\bin\bash.exe`), the bash it runs.
    fn is_shell(s: &State, p: &Proc) -> bool {
        p.pid == s.bash_pid || s.wrapped == Some((p.pid, p.start))
    }

    /// What the Job Object's `JOB_OBJECT_MSG_NEW_PROCESS` notifications have announced, in the order the
    /// processes were created: a process is always announced after the process that created it.
    #[derive(Clone, Default)]
    struct Announced {
        queue: Arc<Mutex<Vec<Note>>>,
        /// The completion port of the notifications; 0 when there is none.
        port: usize,
    }

    enum Note {
        Process(Seen),
        /// All that was announced before `mark` was called is ahead of this.
        Mark,
    }

    /// The completion key of a `mark`, not that of the Job Object's notifications (0).
    const MARK: usize = 1;

    impl Announced {
        /// Queues a `Note::Mark` behind all that has been announced; `false` when it could not.
        fn mark(&self) -> bool {
            if self.port == 0 {
                self.queue.lock().unwrap().push(Note::Mark);
                return true;
            }
            unsafe { PostQueuedCompletionStatus(self.port as Handle, 0, MARK, std::ptr::null_mut()) != 0 }
        }
    }

    /// Reads the process `pid` the Job Object just announced: its creation time, the id of the process that
    /// created it and its image name, all through one handle (so from the same process), and only when that
    /// process is in the job.
    fn read_announced(pid: u32, job: Handle) -> Seen {
        #[repr(C)]
        struct BasicInformation {
            exit_status: i32,
            peb: *mut c_void,
            affinity: usize,
            base_priority: i32,
            pid: usize,
            parent: usize,
        }
        unsafe {
            let h = OpenProcess(0x1000, 0, pid); // QUERY_LIMITED_INFORMATION
            if h.is_null() {
                return Seen { pid, known: None, image: PathBuf::new() };
            }
            let mut info: BasicInformation = std::mem::zeroed();
            let read = NtQueryInformationProcess(h, 0, &mut info as *mut _ as *mut c_void, std::mem::size_of::<BasicInformation>() as u32, std::ptr::null_mut()) == 0;
            let mut name = [0u16; 1024];
            let mut len = name.len() as u32;
            let named = QueryFullProcessImageNameW(h, 0, name.as_mut_ptr(), &mut len) != 0;
            let member = in_job(h, job);
            let start = creation_time(h);
            CloseHandle(h);
            if !read || !member {
                return Seen { pid, known: None, image: PathBuf::new() };
            }
            let path = if named { String::from_utf16_lossy(&name[..len as usize]) } else { String::new() };
            let name = path.rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase();
            Seen { pid, known: Some(Proc { pid, start, parent: info.parent as u32, name }), image: path.into() }
        }
    }

    /// Takes the Job Object's notifications for as long as the supervisor runs: each new process is read the
    /// moment it is announced, on a thread of its own that does nothing else.
    fn announce(job: Handle) -> Announced {
        let mut announced = Announced::default();
        unsafe {
            let port = CreateIoCompletionPort(INVALID, std::ptr::null_mut(), 0, 1);
            if port.is_null() {
                return announced;
            }
            #[repr(C)]
            struct AssociatePort {
                key: *mut c_void,
                port: Handle,
            }
            let mut assoc = AssociatePort { key: std::ptr::null_mut(), port };
            // JobObjectAssociateCompletionPortInformation
            if SetInformationJobObject(job, 7, &mut assoc as *mut _ as *mut c_void, std::mem::size_of::<AssociatePort>() as u32) == 0 {
                CloseHandle(port);
                return announced;
            }
            announced.port = port as usize;
            let (job, port, queue) = (job as usize, port as usize, announced.queue.clone());
            std::thread::spawn(move || loop {
                let (mut message, mut key, mut ov) = (0u32, 0usize, std::ptr::null_mut());
                if GetQueuedCompletionStatus(port as Handle, &mut message, &mut key, &mut ov, 0xFFFF_FFFF) == 0 {
                    continue;
                }
                // The port gives out what it holds in the order it came.
                if key == MARK {
                    queue.lock().unwrap().push(Note::Mark);
                } else if message == 6 {
                    // JOB_OBJECT_MSG_NEW_PROCESS: the overlapped value is the process id.
                    let seen = read_announced(ov as usize as u32, job as Handle);
                    queue.lock().unwrap().push(Note::Process(seen));
                }
            });
        }
        announced
    }

    /// Records the job root of the process `p`, announced or found after all that are recorded: a process the
    /// shell created is a job root; any other belongs to the job of its creator, and one whose creator is not
    /// known is a job root of its own.
    fn place(s: &mut State, p: &Proc, image: &Path) {
        let key = (p.pid, p.start);
        if s.lineage.contains(key) {
            return;
        }
        if is_shell(s, p) || is_system_helper(p) {
            s.lineage.insert(p.pid, Some(p.start), None);
            return;
        }
        let creator = s.lineage.creator(p.parent, p.start);
        // A wrapper's child of the same name is the call's shell, not a job.
        if s.wrapped.is_none() && s.wrapper.as_ref() == Some(&p.name) && creator.is_some_and(|q| q.0 == s.bash_pid) && beside_runtime(image) {
            s.wrapped = Some(key);
            s.lineage.insert(p.pid, Some(p.start), None);
            return;
        }
        let root = match creator {
            Some(q) if q.0 == s.bash_pid || s.wrapped == Some(q) => key,
            Some(q) => s.lineage.root(q).unwrap_or(key),
            None => key,
        };
        s.lineage.insert(p.pid, Some(p.start), Some(root));
    }

    /// Takes in what has been announced since the last look.
    fn take_announced(s: &mut State) {
        let notes = std::mem::take(&mut *s.announced.queue.lock().unwrap());
        for note in notes {
            match note {
                Note::Process(Seen { known: Some(p), image, .. }) => place(s, &p, &image),
                Note::Process(Seen { pid, known: None, .. }) => s.lineage.insert(pid, None, None),
                Note::Mark => s.lineage.sweep(),
            }
        }
    }

    /// Records, for each process of the call's Job Object not grouped yet, the job root it descends from, by
    /// the parent each process was created by (`place`). Processes are taken in the order they were created (as
    /// the Job Object announced them), each with its creator read from itself, so a creator that has exited since
    /// (the shell's fork helpers do, at once) still places its children: the grouping does not depend on
    /// when the supervisor looks. Windows announces a process when it creates it, so every live member is
    /// announced already or about to be: observe waits for that (half a second at most). A live member still
    /// not announced then (Windows does not promise to deliver every notification) is read now, in creation
    /// order.
    fn observe(s: &mut State, live: &[Proc]) {
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        loop {
            take_announced(s);
            if live.iter().all(|p| p.pid == s.bash_pid || is_system_helper(p) || s.lineage.contains((p.pid, p.start))) || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut missing: Vec<&Proc> = live.iter().filter(|p| !s.lineage.contains((p.pid, p.start))).collect();
        missing.sort_by_key(|p| p.start);
        for p in missing {
            place(s, p, Path::new(""));
        }
        forget_gone(s);
    }

    /// Marks the processes that have left the call's Job Object to be forgotten (`Lineage::doom`), once enough is
    /// held for that to be worth a second look at the job. A look that cannot read every process of the job
    /// forgets none.
    fn forget_gone(s: &mut State) {
        if !s.lineage.crowded() {
            return;
        }
        let listing = job_listing(s.job as Handle);
        if listing.read && listing.denied.is_empty() {
            s.lineage.doom(&listing.procs.iter().map(|p| (p.pid, p.start)).collect());
            if !s.announced.mark() {
                s.lineage.spare();
            }
        }
    }

    /// A job whose processes are all gone has exited; ish has not seen that yet (`dirty`).
    fn sync_jobs(s: &mut State, live: &[Proc]) {
        for j in s.jobs.iter_mut() {
            if !j.exited && !live.iter().any(|p| s.lineage.root((p.pid, p.start)) == Some((j.pid, j.start))) {
                j.exited = true;
                j.dirty = true;
            }
        }
    }

    fn jobs_text(s: &mut State) -> String {
        let job = s.job as Handle;
        let live = job_members(job);
        observe(s, &live);
        sync_jobs(s, &live);
        let mut t = String::new();
        let shell: Vec<u32> = live.iter().filter(|p| is_shell(s, p)).map(|p| p.pid).collect();
        for j in s.jobs.iter_mut() {
            // Every live process of the job, not only its root: ish keeps this list, and after the supervisor
            // is gone it decides from it whether the job still runs and which processes `end_job` ends (each by
            // pid and creation time, through a handle). A job whose root has exited while its children run is
            // still running.
            let members: Vec<&Proc> = if j.exited {
                Vec::new()
            } else {
                live.iter()
                    .filter(|p| !shell.contains(&p.pid) && !is_system_helper(p) && s.lineage.root((p.pid, p.start)) == Some((j.pid, j.start)))
                    .collect()
            };
            let procs = if members.is_empty() {
                "-".to_string()
            } else {
                members.iter().map(|p| format!("{}@{}", p.pid, p.start)).collect::<Vec<_>>().join(",")
            };
            // The command follows the job's process (it may exec later): read again on every listing.
            if let Some((now, _)) = command_source((j.pid, j.start), &members).and_then(|pid| job_command(s.shell_line.as_deref(), &s.cmd, pid)) {
                if now != j.cmd {
                    j.cmd = now;
                }
            }
            let _ = writeln!(
                t,
                "JOB id={} pid={} pgid={} start={} state={} code={} signal={} unattributed=0 members={} procs={} cmd={}",
                j.id,
                j.pid,
                j.pid,
                j.started_ms,
                if j.exited { "exited" } else { "running" },
                opt(j.code),
                opt(j.signal),
                members.len(),
                procs,
                hex_command(&j.cmd)
            );
            if j.dirty {
                s.reported.push(j.id);
            }
        }
        t
    }

    /// After the shell returned: every process left in the call's Job Object belongs to a job whose root is
    /// a direct child of the shell (or, when its ancestry was never seen, the process itself). System
    /// helpers such as the console host are not jobs.
    fn make_jobs(s: &mut State) {
        let live = job_members(s.job as Handle);
        observe(s, &live);
        for p in &live {
            if is_shell(s, p) || is_system_helper(p) {
                continue;
            }
            let Some(root) = s.lineage.root((p.pid, p.start)) else { continue };
            if s.jobs.iter().any(|j| (j.pid, j.start) == root) {
                continue;
            }
            let id = s.jobs.len() as u32 + 1;
            s.jobs.push(JobRec { id, pid: root.0, start: root.1, started_ms: now_ms(), exited: false, code: None, signal: None, cmd: s.cmd.clone(), dirty: true });
        }
        // A new job is first reported with the command it runs, not the shell's: one still between fork and exec
        // gets a short while to exec (as on Linux and macOS). A subshell keeps the typed command; every later
        // listing reads the command again.
        let deadline = std::time::Instant::now() + Duration::from_millis(50);
        loop {
            let live = job_members(s.job as Handle);
            observe(s, &live);
            let mut unsettled = false;
            for j in s.jobs.iter_mut().filter(|j| !j.exited) {
                let members: Vec<&Proc> = live.iter().filter(|p| s.lineage.root((p.pid, p.start)) == Some((j.pid, j.start))).collect();
                match command_source((j.pid, j.start), &members).and_then(|pid| job_command(s.shell_line.as_deref(), &s.cmd, pid)) {
                    Some((now, settled)) => {
                        j.cmd = now;
                        unsettled |= !settled;
                    }
                    None => {}
                }
            }
            if !unsettled || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The job's processes (root `root`) in the call's Job Object now: everything seen under its root, plus
    /// descendants by parent id, each with a creation time not earlier than its parent's.
    fn job_tree(s: &mut State, live: &[Proc], root: (u32, u64)) -> Vec<Proc> {
        observe(s, live);
        let mut set: Vec<Proc> = live.iter().filter(|p| s.lineage.root((p.pid, p.start)) == Some(root)).cloned().collect();
        let mut i = 0;
        while i < set.len() {
            let parent = set[i].clone();
            for p in live {
                if p.parent == parent.pid && p.start >= parent.start && !is_system_helper(p) && !set.iter().any(|q| q.pid == p.pid) {
                    set.push(p.clone());
                }
            }
            i += 1;
        }
        set
    }

    /// Terminates each of `procs` that is still the same process (creation time) and in the call's Job Object,
    /// through a handle; returns the handles, to wait on.
    fn terminate(job: Handle, procs: &[Proc]) -> Vec<Handle> {
        let mut handles = Vec::new();
        for p in procs {
            unsafe {
                if open_denied(&p.name) || terminate_denied(&p.name) {
                    continue;
                }
                // TERMINATE | SYNCHRONIZE | QUERY_LIMITED_INFORMATION
                let h = OpenProcess(0x0001 | 0x0010_0000 | 0x1000, 0, p.pid);
                if h.is_null() {
                    continue;
                }
                if creation_time(h) == p.start && in_job(h, job) {
                    if !end_refused() {
                        TerminateProcess(h, 1);
                    }
                    handles.push(h);
                } else {
                    CloseHandle(h);
                }
            }
        }
        handles
    }

    /// Waits until each process has ended or `deadline` has passed, then closes the handles.
    fn wait_handles(handles: Vec<Handle>, deadline: std::time::Instant) {
        for h in handles {
            let left = deadline.saturating_duration_since(std::time::Instant::now()).as_millis().min(u32::MAX as u128) as u32;
            unsafe {
                WaitForSingleObject(h, left);
                CloseHandle(h);
            }
        }
    }

    fn join(pids: &[u32]) -> String {
        pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",")
    }

    /// One round of an end: terminates `procs` and waits for them (until `deadline`); when none could be opened
    /// there is nothing to wait on, and the next look comes 50 ms later.
    fn end_round(job: Handle, procs: &[Proc], deadline: std::time::Instant) {
        let handles = terminate(job, procs);
        if handles.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        } else {
            wait_handles(handles, deadline);
        }
    }

    /// The processes the Job Object announced that still run (each checked by its creation time through a
    /// handle), for when the Job Object's own list cannot be read.
    fn announced_alive(s: &mut State) -> Vec<Proc> {
        take_announced(s);
        let mut out: Vec<Proc> = Vec::new();
        for (pid, start) in s.lineage.known() {
            unsafe {
                let h = OpenProcess(0x1000 | 0x0010_0000, 0, pid); // QUERY_LIMITED_INFORMATION | SYNCHRONIZE
                if h.is_null() {
                    continue;
                }
                if creation_time(h) == start && WaitForSingleObject(h, 0) == 0x102 {
                    // Its parent and name, which the lineage does not hold, are read as when it was announced.
                    let read = read_announced(pid, s.job as Handle).known;
                    out.extend(read.filter(|p| p.start == start));
                }
                CloseHandle(h);
            }
        }
        out
    }

    /// An `END` or `ENDALL` is running (for the test hooks that act only then).
    static ENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct Ending;

    impl Ending {
        fn new() -> Self {
            ENDING.store(true, std::sync::atomic::Ordering::SeqCst);
            Ending
        }
    }

    impl Drop for Ending {
        fn drop(&mut self) {
            ENDING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Tests only (`ISH_SUPERVISOR_TEST_DENY_OPEN=<image name>`): during an end, processes with that image name
    /// cannot be opened, as when they run as another user.
    fn open_denied(name: &str) -> bool {
        ENDING.load(std::sync::atomic::Ordering::SeqCst) && !name.is_empty() && test_switch!("ISH_SUPERVISOR_TEST_DENY_OPEN").and_then(|v| v.into_string().ok()).is_some_and(|v| v.eq_ignore_ascii_case(name))
    }

    /// Tests only (`ISH_SUPERVISOR_TEST_DENY_TERMINATE=<image name>`): processes with that image name cannot be
    /// opened to be terminated (they can be listed).
    fn terminate_denied(name: &str) -> bool {
        !name.is_empty() && test_switch!("ISH_SUPERVISOR_TEST_DENY_TERMINATE").and_then(|v| v.into_string().ok()).is_some_and(|v| v.eq_ignore_ascii_case(name))
    }

    /// Tests only (`ISH_SUPERVISOR_TEST_JOB_QUERY_FAILS`): during an end, the Job Object's process list cannot be
    /// read.
    fn job_query_fails() -> bool {
        ENDING.load(std::sync::atomic::Ordering::SeqCst) && test_switch!("ISH_SUPERVISOR_TEST_JOB_QUERY_FAILS").is_some()
    }

    /// Ends one job: terminates its processes, waits (at most 2 s) for them to end, and looks again. The job has
    /// exited only when none of its processes is left; the ones left are reported (`WARN cleanup_incomplete`) and
    /// the job stays running, as on Linux and macOS.
    fn end_job_process_tree(s: &mut State, id: u32) -> String {
        let Some(rec) = s.jobs.iter().find(|j| j.id == id) else { return "ERR job_not_found\nEND\n".into() };
        if rec.exited {
            return "OK already_exited=1\nEND\n".into();
        }
        let root = (rec.pid, rec.start);
        let job = s.job as Handle;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let _ending = Ending::new();
        let left: Vec<u32> = loop {
            // Each round takes in what the job has started since the last one.
            let listing = job_listing(job);
            let live = if listing.read { listing.procs } else { announced_alive(s) };
            let set = job_tree(s, &live, root);
            // A process the job lists but this supervisor may not open could be one of this job's: it is left.
            let left: Vec<u32> = set.iter().map(|p| p.pid).chain(listing.denied.iter().copied()).collect();
            if left.is_empty() || std::time::Instant::now() >= deadline {
                break left;
            }
            end_round(job, &set, deadline);
        };
        let mut t = String::from("OK signal=9\n");
        if left.is_empty() {
            if let Some(rec) = s.jobs.iter_mut().find(|j| j.id == id) {
                rec.exited = true;
                rec.code = Some(1);
                rec.signal = Some(SIGKILL);
                rec.dirty = true;
            }
        } else {
            let _ = writeln!(t, "WARN cleanup_incomplete pids={}", join(&left));
        }
        t.push_str("END\n");
        t
    }

    /// Ends every process of the call: terminates the Job Object, waits (at most 2 s) for its processes to end,
    /// and looks again. Only jobs with no process left have exited; the processes left are reported.
    fn end_all(s: &mut State) -> String {
        s.ended_all = true;
        let job = s.job as Handle;
        let _held = hold_while_starting(s, &job_members(job));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let _ending = Ending::new();
        let (left, live, denied) = loop {
            // A list that cannot be read is not an empty job: what the Job Object announced and still runs is.
            let listing = job_listing(job);
            let live = if listing.read { listing.procs } else { announced_alive(s) };
            let rest: Vec<Proc> = live.iter().filter(|p| !is_system_helper(p)).cloned().collect();
            let left: Vec<u32> = rest.iter().map(|p| p.pid).chain(listing.denied.iter().copied()).collect();
            if left.is_empty() || std::time::Instant::now() >= deadline {
                break (left, live, !listing.denied.is_empty());
            }
            if !end_refused() {
                ending();
                unsafe { TerminateJobObject(job, 1) };
            }
            end_round(job, &rest, deadline);
        };
        observe(s, &live);
        for j in s.jobs.iter_mut().filter(|j| !j.exited) {
            // With processes it may not open in the job, no job can be shown to have ended.
            if !denied && !live.iter().any(|p| s.lineage.root((p.pid, p.start)) == Some((j.pid, j.start))) {
                j.exited = true;
                j.code = Some(1);
                j.signal = Some(SIGKILL);
                j.dirty = true;
            }
        }
        let mut t = String::from("OK signal=9\n");
        if !left.is_empty() {
            let w = format!("WARN cleanup_incomplete pids={}", join(&left));
            let _ = writeln!(t, "{w}");
            s.warnings.push(w);
        }
        t.push_str("END\n");
        t
    }

    /// Control connections being served (from accept to close), and the end of the supervisor.
    static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// One served control connection: whatever ends the serving thread (a panic included), the pipe instance
    /// is disconnected and closed and the connection stops counting.
    struct Served(usize);

    impl Drop for Served {
        fn drop(&mut self) {
            unsafe {
                DisconnectNamedPipe(self.0 as Handle);
                CloseHandle(self.0 as Handle);
            }
            ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Everything of the call's output the reader holds is in the call's output file once it has taken the
    /// bytes that were in the pipe when the shell ended; the rest is background output.
    fn close_call_output(stream: &mut Stream) {
        if stream.cutoff.is_some_and(|c| stream.consumed >= c) {
            stream.close();
        }
    }

    /// Tests only (`ISH_SUPERVISOR_TEST_EXIT_BEFORE_CUTOFF`): the first time the reader finds the pipe empty, it
    /// goes on only once the shell's exit is known (or 30 seconds have passed), so all the shell writes comes
    /// after that look and before the cutoff is set.
    fn look_is_overtaken_by_the_exit(st: &Arc<Mutex<State>>) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if test_switch!("ISH_SUPERVISOR_TEST_EXIT_BEFORE_CUTOFF").is_none() {
            return;
        }
        ONCE.call_once(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !st.lock().unwrap().exited && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }

    /// A pipe that could not be read before the call's part of it was taken: the result says so.
    fn output_unread(s: &mut State, i: usize, e: &std::io::Error) {
        if !s.streams[i].closed && !s.out_failed {
            s.out_failed = true;
            let w = unread_warning(&s.streams[i].path, e);
            s.warnings.push(w);
        }
    }

    fn route_output(s: &mut State, i: usize, data: &[u8]) {
        let stream = &mut s.streams[i];
        let call = if stream.closed { 0 } else { stream.cutoff.map(|c| c.saturating_sub(stream.consumed) as usize).unwrap_or(data.len()).min(data.len()) };
        if call > 0 {
            if let Some(f) = stream.out.as_mut() {
                slow_sink();
                if let Err(e) = f.write_all(&data[..call]) {
                    if !s.out_failed {
                        s.out_failed = true;
                        let w = output_warning(&stream.path, &e);
                        s.warnings.push(w);
                    }
                }
            }
        }
        if call < data.len() {
            s.bg.write(&data[call..]);
        }
        let stream = &mut s.streams[i];
        stream.consumed += data.len() as u64;
        close_call_output(stream);
    }

    /// The reply to `WAIT`, once the call has returned.
    fn done_reply(s: &mut State, reported: &mut Option<Vec<u32>>) -> Option<String> {
        if !s.call_done {
            return None;
        }
        s.waited = true;
        let mut t = format!("DONE {}\n", state_line(s));
        for (pid, c) in &s.stopped {
            let _ = writeln!(t, "STOPPED pid={pid} cmd={}", hex_command(c));
        }
        for w in &s.warnings {
            let _ = writeln!(t, "{w}");
        }
        t.push_str(&jobs_text(s));
        t.push_str("END\n");
        *reported = Some(std::mem::take(&mut s.reported));
        Some(t)
    }

    /// Whether the client of the control pipe `h` has closed its end.
    fn client_gone(h: Handle) -> bool {
        unsafe { PeekNamedPipe(h, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) == 0 }
    }

    /// A request's reply, with the jobs whose change it carries (`reported`); `None` when the client has `gone`
    /// before there is one.
    fn handle_request(st: &Arc<Mutex<State>>, line: &str, gone: impl FnMut() -> bool) -> Option<(String, Vec<u32>)> {
        let mut s = None;
        let reply = request_reply(st, line, gone, &mut s)?;
        Some((reply, s.unwrap_or_default()))
    }

    fn request_reply(st: &Arc<Mutex<State>>, line: &str, gone: impl FnMut() -> bool, reported: &mut Option<Vec<u32>>) -> Option<String> {
        let (cmd, arg) = line.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((line, ""));
        match cmd {
            "WAIT" => until_answered_or_gone(|| done_reply(&mut st.lock().unwrap(), reported), gone, Duration::from_millis(20)),
            "LIST" => {
                let mut s = st.lock().unwrap();
                let mut t = format!("CALL state={} {}\n", if s.call_done { "done" } else { "running" }, state_line(&s));
                t.push_str(&jobs_text(&mut s));
                t.push_str("END\n");
                *reported = Some(std::mem::take(&mut s.reported));
                Some(t)
            }
            "CANCEL" => {
                let mut s = st.lock().unwrap();
                // As on Unix: a shell that has ended leaves nothing to cancel, and its background jobs run on.
                if !s.exited && !s.call_done && !s.timed_out && !s.cancelled {
                    s.cancelled = true;
                    stop_call(&mut s);
                }
                Some("OK\nEND\n".into())
            }
            "END" => {
                let mut s = st.lock().unwrap();
                match arg.trim_start_matches("job-").parse::<u32>() {
                    Ok(id) => Some(end_job_process_tree(&mut s, id)),
                    Err(_) => Some("ERR job_not_found\nEND\n".into()),
                }
            }
            "ENDALL" => {
                let mut s = st.lock().unwrap();
                Some(end_all(&mut s))
            }
            "PING" => Some("OK\nEND\n".into()),
            _ => Some("ERR unknown request\nEND\n".into()),
        }
    }

    pub fn run(a: Args) -> i32 {
        unsafe {
            // Named pipe, current user only.
            let name = wide(&a.socket.to_string_lossy());
            let sddl = wide("D:P(A;;GA;;;OW)");
            // Tests only (`ISH_SUPERVISOR_TEST_ACL_FAILS`): as when Windows cannot convert the description. A
            // malformed string is not used for this: what Windows accepts is its own matter.
            let refused = test_switch!("ISH_SUPERVISOR_TEST_ACL_FAILS").is_some();
            let mut sd: *mut c_void = std::ptr::null_mut();
            // Without the list the pipe would get the default one, which lets others read it: no pipe is made.
            if refused || ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) == 0 {
                return 2;
            }
            let mut sa = SecurityAttributes { len: std::mem::size_of::<SecurityAttributes>() as u32, desc: sd, inherit: 0 };
            let pipe_for = |first: bool, sa: &mut SecurityAttributes| -> Handle {
                // PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE on the first one
                // PIPE_REJECT_REMOTE_CLIENTS: only processes on this machine connect.
                CreateNamedPipeW(name.as_ptr(), 3 | if first { 0x0008_0000 } else { 0 }, 0x0000_0008, 255, 65536, 65536, 0, sa)
            };
            let first = pipe_for(true, &mut sa);
            if first == INVALID {
                return 2;
            }
            let _output_folder = hold_output_folder(&a.out); // until this process exits
            // Ready: listening. Tell ish through the inherited pipe handle, then detach from its stdio.
            if a.ready_fd >= 0 {
                let h = a.ready_fd as usize as Handle;
                let mut n = 0u32;
                WriteFile(h, b"R".as_ptr(), 1, &mut n, std::ptr::null_mut());
                CloseHandle(h);
            }
            // ish may have given up before the byte reached it: the shell starts only on its word.
            if a.go_fd >= 0 {
                let h = a.go_fd as usize as Handle;
                let (mut byte, mut n) = ([0u8; 1], 0u32);
                let read = ReadFile(h, byte.as_mut_ptr(), 1, &mut n, std::ptr::null_mut());
                CloseHandle(h);
                if read == 0 || n != 1 || byte != *b"G" {
                    return 2;
                }
            }
            // The shell's stdin: inheritable, or the shell would get a handle value that is not valid in it.
            let nul = CreateFileW(wide("NUL").as_ptr(), 0xC000_0000, 3, std::ptr::null_mut(), 3, 0, std::ptr::null_mut()); // our own stdio, for good
            let mut nul_sa = SecurityAttributes { len: std::mem::size_of::<SecurityAttributes>() as u32, desc: std::ptr::null_mut(), inherit: 1 };
            let shell_stdin = CreateFileW(wide("NUL").as_ptr(), 0xC000_0000, 3, &mut nul_sa, 3, 0, std::ptr::null_mut());
            if nul != INVALID {
                SetStdHandle(0xFFFF_FFF6, nul);
                SetStdHandle(0xFFFF_FFF5, nul);
                SetStdHandle(0xFFFF_FFF4, nul);
            }
            let _ = GetStdHandle(0xFFFF_FFF5);

            // No KILL_ON_JOB_CLOSE: jobs outlive us. Tests only (`ISH_SUPERVISOR_TEST_NO_JOB_OBJECT`): none is made.
            let job = if test_switch!("ISH_SUPERVISOR_TEST_NO_JOB_OBJECT").is_some() {
                std::ptr::null_mut()
            } else {
                // Named after the call's pipe, so ish can hold it while the call runs and end the call if we die.
                let id = a.socket.to_string_lossy().rsplit('\\').next().unwrap_or_default().to_string();
                // Tests only (`ISH_SUPERVISOR_TEST_JOB_NAME_TAKEN`): another object has the name already.
                if test_switch!("ISH_SUPERVISOR_TEST_JOB_NAME_TAKEN").is_some() {
                    CreateJobObjectW(&mut sa as *mut _ as *mut c_void, wide(&format!("Local\\{id}-job")).as_ptr());
                }
                // Only the current user opens it (`sa`, as the pipe).
                let named = CreateJobObjectW(&mut sa as *mut _ as *mut c_void, wide(&format!("Local\\{id}-job")).as_ptr());
                let taken = GetLastError() == 183; // ERROR_ALREADY_EXISTS
                if !named.is_null() && !taken {
                    named
                } else {
                    // The name is another object's: the call's processes never join that one.
                    if !named.is_null() {
                        CloseHandle(named);
                    }
                    CreateJobObjectW(std::ptr::null_mut(), std::ptr::null())
                }
            };
            let job_error = job.is_null().then(std::io::Error::last_os_error);
            // Limits that cannot be set fail the call when the sandbox requires one of those asked for
            // (`--rlimit-strict-cpu`, `--rlimit-strict-as`), as on Unix; else they are left unset.
            let limits_error = if job.is_null() { None } else { apply_job_limits(job, a.rlimit_cpu, a.rlimit_as) }.filter(|_| (a.rlimit_cpu > 0 && a.rlimit_strict_cpu) || (a.rlimit_as > 0 && a.rlimit_strict_as));
            // The CPU limit is on the time in the kernel too, which the Job Object does not count: looked at
            // ten times a second, for as long as the supervisor lives.
            if a.rlimit_cpu > 0 && !job.is_null() {
                let (job, cpu_seconds) = (job as usize, a.rlimit_cpu);
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(100));
                    end_over_cpu_limit(job as Handle, cpu_seconds);
                });
            }
            // Before the shell joins it: every process of the call is announced.
            let announced = announce(job);
            let rotate = a.rotate_bytes;
            let mut out_error = None;
            let streams: Vec<Stream> = a
                .outputs()
                .into_iter()
                .map(|path| Stream {
                    out: private_open(path, false).map_err(|e| out_error = Some(output_warning(path, &e))).ok(),
                    path: path.to_path_buf(),
                    closed: false,
                    consumed: 0,
                    cutoff: None,
                })
                .collect();
            let count = streams.len();
            let state = Arc::new(Mutex::new(State {
                job: job as usize,
                call_done: false,
                timed_out: false,
                cancelled: false,
                exit: None,
                spawn_error: None,
                bash_pid: 0,
                wrapper: Some(PathBuf::from(&a.command[0]))
                    .filter(|shell| shell.is_absolute() && !beside_runtime(shell))
                    .and_then(|shell| Some(shell.file_name()?.to_string_lossy().to_lowercase())),
                wrapped: None,
                shell: PathBuf::from(&a.command[0]),
                stopped: Vec::new(),
                jobs: Vec::new(),
                lineage: Lineage::default(),
                announced,
                reported: Vec::new(),
                warnings: out_error.iter().cloned().collect(),
                cmd: a.call_command.clone(),
                streams,
                out_failed: out_error.is_some(),
                exited: false,
                waited: false,
                bg: BgSink::new(a.bglog.clone(), rotate),
                ended_all: false,
                shell_line: None,
            }));

            // Output pipes (inheritable write ends), each read by a thread.
            let mut writers: Vec<Handle> = Vec::new();
            let mut reader_threads = Vec::new();
            for i in 0..count {
                let mut r: Handle = std::ptr::null_mut();
                let mut w: Handle = std::ptr::null_mut();
                let mut ia = SecurityAttributes { len: std::mem::size_of::<SecurityAttributes>() as u32, desc: std::ptr::null_mut(), inherit: 1 };
                CreatePipe(&mut r, &mut w, &mut ia, 0);
                SetHandleInformation(r, 1, 0); // the read end is ours alone
                writers.push(w);
                let r_us = r as usize;
                let st = state.clone();
                let reader = std::thread::spawn(move || {
                    let r = r_us as Handle;
                    let mut buf = vec![0u8; 65536];
                    let mut idle_ms = 1u64;
                    // Tests only (`ISH_SUPERVISOR_TEST_DRAIN_STALL_MS`): the reader takes nothing until the shell has
                    // ended, and is then not scheduled for this long once the call's bytes are counted.
                    let mut stall: Option<u64> = test_switch!("ISH_SUPERVISOR_TEST_DRAIN_STALL_MS").and_then(|v| v.to_str()?.parse().ok());
                    loop {
                        if stall.is_some() && !st.lock().unwrap().exited {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        let mut avail = 0u32;
                        // Fails once every writer is gone and the pipe is empty.
                        if PeekNamedPipe(r, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) == 0 {
                            break;
                        }
                        if avail == 0 {
                            look_is_overtaken_by_the_exit(&st);
                        }
                        {
                            let mut s = st.lock().unwrap();
                            if s.exited && s.streams[i].cutoff.is_none() {
                                // The shell may have written its last output, and exited, after the look above:
                                // look again now that the exit is known. A look that fails (every writer gone,
                                // nothing left) leaves 0.
                                avail = 0;
                                PeekNamedPipe(r, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut());
                                s.streams[i].cutoff = Some(s.streams[i].consumed + avail as u64);
                            }
                            close_call_output(&mut s.streams[i]);
                        }
                        if let Some(ms) = stall.take() {
                            std::thread::sleep(Duration::from_millis(ms));
                        }
                        if avail == 0 {
                            std::thread::park_timeout(Duration::from_millis(idle_ms));
                            idle_ms = (idle_ms * 2).min(25);
                            continue;
                        }
                        idle_ms = 1;
                        let mut n = 0u32;
                        if ReadFile(r, buf.as_mut_ptr(), (avail as usize).min(buf.len()) as u32, &mut n, std::ptr::null_mut()) == 0 {
                            let e = std::io::Error::last_os_error();
                            output_unread(&mut st.lock().unwrap(), i, &e);
                            break;
                        }
                        // (a writer may write nothing, which reads as nothing: the pipe goes on)
                        if n == 0 {
                            continue;
                        }
                        let mut s = st.lock().unwrap();
                        route_output(&mut s, i, &buf[..n as usize]);
                    }
                    CloseHandle(r);
                    st.lock().unwrap().streams[i].close();
                });
                reader_threads.push(reader.thread().clone());
            }

            // Start the shell suspended, assign it to the call's Job Object, then resume it.
            let command: Vec<String> = a.command.iter().map(|s| s.to_string_lossy().into_owned()).collect();
            let mut cmdw = wide(&command_line(&command, a.verbatim, is_msys(Path::new(&a.command[0]))));
            // Only the NUL stdin and the output pipes are inherited by the shell.
            #[repr(C)]
            struct StartupInfoExW {
                base: StartupInfoW,
                attrs: *mut c_void,
            }
            let mut inherit: Vec<Handle> = std::iter::once(shell_stdin).chain(writers.iter().copied()).collect();
            let mut list_size: usize = 0;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut list_size);
            let mut list_buf = vec![0u64; list_size / 8 + 1];
            let list = list_buf.as_mut_ptr() as *mut c_void;
            InitializeProcThreadAttributeList(list, 1, 0, &mut list_size);
            UpdateProcThreadAttribute(list, 0, 0x0002_0002, inherit.as_mut_ptr() as *mut c_void, std::mem::size_of_val(inherit.as_slice()), std::ptr::null_mut(), std::ptr::null_mut()); // PROC_THREAD_ATTRIBUTE_HANDLE_LIST
            let mut si: StartupInfoExW = std::mem::zeroed();
            si.base.cb = std::mem::size_of::<StartupInfoExW>() as u32;
            si.base.flags = 0x100; // STARTF_USESTDHANDLES
            si.base.stdin = shell_stdin;
            si.base.stdout = writers[0];
            si.base.stderr = writers[count - 1];
            si.attrs = list;
            let mut pi: ProcessInformation = std::mem::zeroed();
            let cwdw = a.cwd.as_deref().map(|c| wide_os(c.as_os_str()));
            let mut env_block = shell_environment();
            let ok = CreateProcessW(
                wide_os(&a.command[0]).as_ptr(),
                cmdw.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                1,
                // CREATE_SUSPENDED | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT
                0x0000_0004 | 0x0800_0000 | 0x0008_0000 | 0x0000_0400,
                env_block.as_mut_ptr() as *mut c_void,
                cwdw.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
                &mut si.base,
                &mut pi,
            );
            DeleteProcThreadAttributeList(list);
            // The write ends live on in the shell and its descendants only: a reader ends with the last of them.
            for w in writers {
                CloseHandle(w);
            }
            CloseHandle(shell_stdin);
            if ok == 0 {
                let mut s = state.lock().unwrap();
                s.spawn_error = Some(format!("could not start the shell: {}", std::io::Error::last_os_error()));
                s.call_done = true;
            } else if let Some(error) = limits_error {
                // The shell never runs without a limit the sandbox requires.
                TerminateProcess(pi.process, 1);
                WaitForSingleObject(pi.process, 5000);
                CloseHandle(pi.thread);
                CloseHandle(pi.process);
                let mut s = state.lock().unwrap();
                s.spawn_error = Some(format!("could not apply the resource limits: {error}"));
                s.call_done = true;
            } else if let Some(error) = job_error.or_else(|| (AssignProcessToJobObject(job, pi.process) == 0).then(std::io::Error::last_os_error)) {
                // Outside a Job Object nothing the shell starts could be found or ended: the shell never runs.
                TerminateProcess(pi.process, 1);
                WaitForSingleObject(pi.process, 5000);
                CloseHandle(pi.thread);
                CloseHandle(pi.process);
                let mut s = state.lock().unwrap();
                s.spawn_error = Some(format!("could not put the shell in a Job Object: {error}"));
                s.call_done = true;
            } else {
                ResumeThread(pi.thread);
                CloseHandle(pi.thread);
                let shell_line = handle_cmdline(pi.process);
                let mut s = state.lock().unwrap();
                s.bash_pid = pi.pid;
                s.shell_line = shell_line;
                drop(s);
                let st = state.clone();
                let (proc_h, timeout_ms) = (pi.process as usize, a.timeout_ms);
                std::thread::spawn(move || {
                    let h = proc_h as Handle;
                    let wait = if timeout_ms == 0 { 0xFFFF_FFFF } else { timeout_ms.min(0xFFFF_FFFE) as u32 };
                    let mut r = WaitForSingleObject(h, wait);
                    let mut s = st.lock().unwrap();
                    if r == 0x102 {
                        // Timeout: every process of the call ends, including its background ones.
                        s.timed_out = true;
                        stop_call(&mut s);
                        drop(s);
                        r = WaitForSingleObject(h, 5000);
                        s = st.lock().unwrap();
                    } else if s.cancelled {
                        r = WaitForSingleObject(h, 5000);
                    }
                    // A shell that outlived its end has no exit code, and one that cannot be read is not a success.
                    let mut code = 0u32;
                    // Tests only: the system does not tell the exit code.
                    let told = test_switch!("ISH_SUPERVISOR_TEST_EXIT_UNREADABLE").is_none();
                    let read = r == 0 && told && GetExitCodeProcess(h, &mut code) != 0;
                    CloseHandle(h);
                    s.exit = read.then_some(code as i32);
                    if r != 0 {
                        let left = format!("WARN cleanup_incomplete pids={}", s.bash_pid);
                        s.warnings.push(left);
                    }
                    s.exited = true;
                    drop(s);
                    // Tests only: the time between the shell's end and the call's lasts this long.
                    if let Some(ms) = test_switch!("ISH_SUPERVISOR_TEST_DRAIN_MS").and_then(|v| v.to_str()?.parse().ok()) {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                    // The call's output is what was in the pipe when the shell ended: the reader takes exactly
                    // that into the output file and then lets this call return. There is no time limit: what the
                    // reader still has to take is in the pipe already, and it closes its stream when it has it.
                    loop {
                        if st.lock().unwrap().streams.iter().all(|stream| stream.closed) {
                            break;
                        }
                        reader_threads.iter().for_each(std::thread::Thread::unpark);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let mut s = st.lock().unwrap();
                    s.call_done = true;
                    make_jobs(&mut s);
                });
                // While the shell runs, record which job root each process descends from, so a process
                // whose parent exits before the call returns is still attributed to its job.
                let st = state.clone();
                std::thread::spawn(move || loop {
                    {
                        let mut s = st.lock().unwrap();
                        if s.call_done {
                            break;
                        }
                        let live = job_members(s.job as Handle);
                        observe(&mut s, &live);
                    }
                    std::thread::sleep(look_interval());
                });
            }

            // Serve control connections, one thread each; a fresh pipe instance is made per connection.
            // The supervisor ends, as the Unix one does, once the call returned, nothing of it is alive, no
            // client is being served and ish has seen every job's end (or five seconds have passed). The
            // accept loop below blocks in `ConnectNamedPipe`, so a watcher decides and wakes it with a
            // connection of its own.
            {
                let st = state.clone();
                let pipe_name = name.clone();
                std::thread::spawn(move || {
                    let mut idle_since: Option<std::time::Instant> = None;
                    loop {
                        std::thread::sleep(Duration::from_millis(50));
                        let (idle, seen_all) = {
                            let mut s = st.lock().unwrap();
                            let live = job_members(s.job as Handle);
                            if s.call_done {
                                observe(&mut s, &live);
                                sync_jobs(&mut s, &live);
                            }
                            (s.call_done && live.is_empty() && ACTIVE.load(std::sync::atomic::Ordering::SeqCst) == 0, s.waited && !s.jobs.iter().any(|j| j.dirty))
                        };
                        if !idle {
                            idle_since = None;
                            continue;
                        }
                        let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                        if (seen_all && since.elapsed() > Duration::from_millis(300)) || since.elapsed() > Duration::from_secs(5) {
                            let _g = st.lock().unwrap();
                            if ACTIVE.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                                QUIT.store(true, std::sync::atomic::Ordering::SeqCst);
                                drop(_g);
                                // Tests only: the first try finds no free instance.
                                let mut missed = test_switch!("ISH_SUPERVISOR_TEST_WAKE_MISSED").is_some();
                                // Between two instances none is free, and the loop would wait on the next for good.
                                loop {
                                    let h = if std::mem::take(&mut missed) { INVALID } else { CreateFileW(pipe_name.as_ptr(), 0xC000_0000, 0, std::ptr::null_mut(), 3, 0, std::ptr::null_mut()) };
                                    if h != INVALID {
                                        CloseHandle(h);
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(10));
                                }
                            }
                            idle_since = None;
                        }
                    }
                });
            }
            let mut inst = first;
            loop {
                let connected = ConnectNamedPipe(inst, std::ptr::null_mut()) != 0 || std::io::Error::last_os_error().raw_os_error() == Some(535);
                if !connected {
                    // The client left before the accept (or the instance is unusable): a fresh instance, made
                    // before the old one is closed so the pipe never has none, and a pause so a persistent
                    // failure cannot spin.
                    if QUIT.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let fresh = pipe_for(false, &mut sa);
                    CloseHandle(inst);
                    if fresh == INVALID {
                        break;
                    }
                    inst = fresh;
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                if connected {
                    {
                        let _g = state.lock().unwrap();
                        if QUIT.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        ACTIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let st = state.clone();
                    let h = inst as usize;
                    std::thread::spawn(move || {
                        let _served = Served(h);
                        let h = h as Handle;
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            let mut n = 0u32;
                            if ReadFile(h, chunk.as_mut_ptr(), chunk.len() as u32, &mut n, std::ptr::null_mut()) == 0 || n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n as usize]);
                            if buf.len() > super::MAX_REQUEST {
                                break;
                            }
                            while let Some(p) = buf.iter().position(|b| *b == b'\n') {
                                let line: Vec<u8> = buf.drain(..=p).collect();
                                let line = String::from_utf8_lossy(&line).trim().to_string();
                                if let Some((reply, reported)) = handle_request(&st, &line, || client_gone(h)) {
                                    reply_delay();
                                    let mut w = 0u32;
                                    let written = WriteFile(h, reply.as_ptr(), reply.len() as u32, &mut w, std::ptr::null_mut()) != 0 && w as usize == reply.len();
                                    // A change is seen once its reply has been written, not when it was made.
                                    if written && !reported.is_empty() {
                                        let mut s = st.lock().unwrap();
                                        for j in s.jobs.iter_mut().filter(|j| reported.contains(&j.id)) {
                                            j.dirty = false;
                                        }
                                    }
                                }
                            }
                        }
                    });
                    inst = pipe_for(false, &mut sa);
                    if inst == INVALID {
                        break;
                    }
                }
                let mut s = state.lock().unwrap();
                if s.call_done {
                    make_jobs(&mut s);
                }
            }
            let _ = LocalFree(sd);
        }
        0
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ish-job-supervisor: {e}");
            std::process::exit(2);
        }
    };
    #[cfg(unix)]
    std::process::exit(unix::run(args));
    #[cfg(windows)]
    std::process::exit(win::run(args));
    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        std::process::exit(2);
    }
}

#[allow(dead_code)]
fn _unused(_: &Path) {}

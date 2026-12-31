//! Starting one per-call supervisor: runtime folder and socket, readiness pipe, executable source.

use super::embedded;
#[cfg(unix)]
use super::embedded::Candidate;
use super::*;
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

pub(super) struct Launched {
    pub endpoint: String,
    pub pid: u32,
    /// The supervisor's start time, read while it was still an unreaped child (so its pid was its own).
    pub start: u64,
}

/// A timeout as the supervisor takes it: whole milliseconds, at least one, and the most it can hold for a longer one.
fn timeout_millis(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Whether the environment name `name` is a setting of the supervisor. Windows finds a name in any case.
fn is_supervisor_setting(name: &str) -> bool {
    if cfg!(windows) {
        name.to_uppercase().starts_with("ISH_SUPERVISOR_")
    } else {
        name.starts_with("ISH_SUPERVISOR_")
    }
}

/// The memory limit the call's processes get.
#[cfg(unix)]
pub(crate) struct MemoryLimit {
    /// The limit to set, in bytes.
    pub apply: Option<u64>,
    /// A limit that was asked for, not required, and is left out because the OS cannot apply one.
    pub dropped: bool,
}

/// The memory limit on an OS that can (`enforced`) or cannot hold a process to one. A memory limit means one
/// thing per OS: on Linux the address space of each process (`RLIMIT_AS`), on Windows the committed memory of
/// each process (the call's Job Object). macOS has no limit a process can be within: `setrlimit` refuses an
/// address-space or data limit below the address space the process already has (`EINVAL`), and on a Mac that
/// is far more than any memory limit, so a call within its limit would fail. There a limit the sandbox
/// requires fails the call, saying so, and one it does not require is not applied, with a warning.
#[cfg(unix)]
pub(crate) fn memory_limit_where(
    enforced: bool,
    bytes: Option<u64>,
    required: bool,
) -> Result<MemoryLimit, JobError> {
    let asked = bytes.filter(|bytes| *bytes > 0);
    match asked {
        Some(_) if !enforced && required => Err(JobError::Launch(
            "could not apply the resource limits: macOS cannot limit a process's memory".into(),
        )),
        _ => Ok(MemoryLimit {
            apply: asked.filter(|_| enforced),
            dropped: asked.is_some() && !enforced,
        }),
    }
}

/// The supervisor's environment: the request's, without any `ISH_SUPERVISOR_` setting (the supervisor's test
/// switches, which only `test_hooks.supervisor_env` may set), then the test hooks.
fn supervisor_env(cfg: &JobsConfig, req: &CallRequest) -> Vec<(OsString, OsString)> {
    let mut vars: Vec<(OsString, OsString)> = req
        .env
        .iter()
        .filter(|(k, _)| !is_supervisor_setting(&k.to_string_lossy()))
        .cloned()
        .collect();
    crate::shell::read_bytes_as_written(&mut vars);
    for (k, v) in &cfg.test_hooks.supervisor_env {
        vars.retain(|(name, _)| name != std::ffi::OsStr::new(k));
        vars.push((k.into(), v.into()));
    }
    vars
}

pub(super) enum LaunchError {
    /// The supervisor cannot be made executable here: shell calls use process-group control.
    Unavailable(String),
    Fatal(JobError),
}

#[cfg(unix)]
fn uid() -> u32 {
    crate::private::own_uid()
}

/// The supervisor's socket folder (mode 0700): `$XDG_RUNTIME_DIR/ish/`, else `/tmp/ish-<uid>/`, else the per-user
/// folder in the temp folder (`<temp>/ish-<uid>/`, when the socket path fits). With none usable the supervisor is
/// unavailable, and the call runs under process-group control with the `supervisor_fallback` warning.
#[cfg(unix)]
fn socket_folder(configured: Option<&Path>, key: &str) -> Result<PathBuf, LaunchError> {
    runtime_dir_in(
        configured,
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|folder| !folder.is_empty())
            .map(PathBuf::from),
        Path::new("/tmp"),
        &std::env::temp_dir(),
        key,
    )
}

/// [`socket_folder`]'s choice among `configured`, `xdg`/ish, `<tmp>/ish-<uid>` and `<temp>/ish-<uid>`.
#[cfg(unix)]
fn runtime_dir_in(
    configured: Option<&Path>,
    xdg: Option<PathBuf>,
    tmp: &Path,
    temp: &Path,
    key: &str,
) -> Result<PathBuf, LaunchError> {
    use std::os::unix::fs::DirBuilderExt;
    // Short socket paths: `/tmp` itself first, not the (long, on macOS) temp folder.
    let per_user = [
        crate::os_sandbox::per_user_root_in(tmp, uid()),
        crate::os_sandbox::per_user_root_in(temp, uid()),
    ];
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = configured {
        candidates.push(p.to_path_buf());
    }
    if let Some(x) = xdg {
        candidates.push(x.join("ish"));
    }
    candidates.extend(per_user.iter().cloned());
    candidates.dedup();
    let mut last = String::new();
    for dir in candidates {
        // The socket path must fit sun_path (104 bytes on macOS, 108 on Linux).
        if dir.join(key).as_os_str().len() > 100 {
            note(
                &mut last,
                format!("{} is too long a folder for a socket", dir.display()),
            );
            continue;
        }
        // One rule for every folder: this user's, owner-only, and never one reached through a link, so that no
        // folder ish did not make is changed (`$XDG_RUNTIME_DIR` may be a shared folder such as `/tmp`). The
        // folders above it are made first where they are missing.
        let parent = match dir.parent() {
            Some(parent) => std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent),
            None => Ok(()),
        };
        match parent.and_then(|()| crate::private::ensure_user_dir(&dir, uid())) {
            Ok(()) => return Ok(dir),
            Err(e) => note(&mut last, format!("{}: {e}", dir.display())),
        }
    }
    Err(LaunchError::Unavailable(format!(
        "no usable folder for the supervisor socket: {last}"
    )))
}

#[cfg(unix)]
pub(super) fn start(
    cfg: &JobsConfig,
    req: &CallRequest,
    key: &str,
    bglog: &Path,
    rotate: u64,
) -> Result<Launched, LaunchError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let dir = socket_folder(cfg.runtime_dir.as_deref(), key)?;
    let socket = dir.join(key);
    let endpoint = socket.to_string_lossy().into_owned();

    let mut args: Vec<std::ffi::OsString> = vec![
        "--id".into(),
        key.into(),
        "--socket".into(),
        endpoint.clone().into(),
        "--out".into(),
        req.output_path.clone().into_os_string(),
        "--bglog".into(),
        bglog.as_os_str().to_owned(),
        "--rotate-bytes".into(),
        rotate.to_string().into(),
        "--term-grace-ms".into(),
        req.term_grace.as_millis().to_string().into(),
        "--call-command".into(),
        req.command.clone().into(),
    ];
    if let Some(c) = req.cpu_seconds.filter(|c| *c > 0) {
        args.push("--rlimit-cpu".into());
        args.push(c.to_string().into());
    }
    if let Some(m) = req.memory_bytes.filter(|m| *m > 0) {
        args.push("--rlimit-as".into());
        args.push(m.to_string().into());
    }
    if req.strict_cpu {
        args.push("--rlimit-strict-cpu".into());
    }
    if req.strict_memory {
        args.push("--rlimit-strict-as".into());
    }
    if let Some(path) = &req.error_path {
        args.push("--err".into());
        args.push(path.clone().into_os_string());
    }
    if let Some(t) = req.timeout {
        args.push("--timeout-ms".into());
        args.push(timeout_millis(t).to_string().into());
    }
    if let Some(confinement) = &req.confinement {
        args.extend(confinement.policy().arguments());
    }
    args.push("--cwd".into());
    args.push(req.cwd.clone().into_os_string());

    // Candidates, in order.
    let mut candidates: Vec<Candidate> = Vec::new();
    if let Some(p) = &cfg.supervisor_override {
        candidates.push(Candidate::Override(p.clone()));
    } else if !embedded::available() || cfg.test_hooks.supervisor_unavailable {
        return Err(LaunchError::Unavailable(
            "no supervisor binary is embedded in this build".into(),
        ));
    } else {
        #[cfg(target_os = "linux")]
        if !cfg.test_hooks.no_memfd {
            if let Ok(fd) = embedded::memfd() {
                candidates.push(Candidate::Memfd(fd));
            }
        }
        candidates.push(Candidate::Cache);
    }

    let mut last_err = String::new();
    for cand in candidates {
        // Readiness pipe: the supervisor writes a byte once its socket listens. Go pipe: it starts bash only once
        // ish has written a byte back, so one ish gave up on never ran the command.
        let failed = |e: std::io::Error| LaunchError::Fatal(JobError::Launch(e.to_string()));
        let (rd, wr) = start_pipe().map_err(failed)?;
        let (go_rd, go_wr) = start_pipe().map_err(failed)?;

        let mut full_args = args.clone();
        full_args.push("--ready-fd".into());
        full_args.push(wr.as_raw_fd().to_string().into());
        full_args.push("--go-fd".into());
        full_args.push(go_rd.as_raw_fd().to_string().into());
        full_args.push("--".into());
        full_args.push(req.shell.clone().into_os_string());
        full_args.extend(req.shell_args.iter().cloned());

        let mut cmd;
        let mut is_override = false;
        match &cand {
            Candidate::Override(p) => {
                is_override = true;
                if !p.is_file() || !is_executable(p) {
                    return Err(LaunchError::Fatal(JobError::Config(format!(
                        "ISH_JOB_SUPERVISOR={} is missing or not executable",
                        p.display()
                    ))));
                }
                cmd = Command::new(p);
            }
            Candidate::Cache => {
                let p = match embedded::cache_file(cfg.cache_dir.as_deref()) {
                    Ok(p) => p,
                    Err(e) => {
                        note(
                            &mut last_err,
                            format!("could not write the supervisor to the cache folder: {e}"),
                        );
                        continue;
                    }
                };
                if cfg.test_hooks.supervisor_unexecutable {
                    return Err(LaunchError::Unavailable(
                        "supervisor file is not executable (test hook)".into(),
                    ));
                }
                if !is_executable(&p) {
                    note(
                        &mut last_err,
                        format!("the cached supervisor {} is not executable", p.display()),
                    );
                    continue;
                }
                cmd = Command::new(p);
            }
            #[cfg(target_os = "linux")]
            Candidate::Memfd(_) => cmd = Command::new("ish-job-supervisor"),
        }
        let vars = supervisor_env(cfg, req);
        cmd.args(&full_args)
            .env_clear()
            .envs(vars.iter().map(|(k, v)| (k, v)));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The two descriptors of the start survive exec in the supervisor only.
        let (wfd, gfd) = (wr.as_raw_fd(), go_rd.as_raw_fd());
        #[cfg(target_os = "linux")]
        let memfd_raw = if let Candidate::Memfd(fd) = &cand {
            Some(fd.as_raw_fd())
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let (argv_c, argv_ptrs) = {
            let mut cs: Vec<std::ffi::CString> =
                vec![std::ffi::CString::new("ish-job-supervisor").unwrap()];
            for a in &full_args {
                use std::os::unix::ffi::OsStrExt;
                cs.push(std::ffi::CString::new(a.as_bytes().to_vec()).unwrap_or_default());
            }
            let mut ptrs: Vec<usize> = cs.iter().map(|c| c.as_ptr() as usize).collect();
            ptrs.push(0);
            (cs, ptrs)
        };
        // The supervisor's environment is exactly the request's plus the test hooks, passed to
        // `fexecve` explicitly, never the caller's process environment.
        #[cfg(target_os = "linux")]
        let (envp_c, envp_ptrs) = {
            use std::os::unix::ffi::OsStrExt;
            let cs: Vec<std::ffi::CString> = vars
                .iter()
                .filter_map(|(k, v)| {
                    let mut b = k.as_bytes().to_vec();
                    b.push(b'=');
                    b.extend_from_slice(v.as_bytes());
                    std::ffi::CString::new(b).ok()
                })
                .collect();
            let mut ptrs: Vec<usize> = cs.iter().map(|c| c.as_ptr() as usize).collect();
            ptrs.push(0);
            (cs, ptrs)
        };
        unsafe {
            cmd.pre_exec(move || {
                libc::fcntl(wfd, libc::F_SETFD, 0);
                libc::fcntl(gfd, libc::F_SETFD, 0);
                #[cfg(target_os = "linux")]
                if let Some(fd) = memfd_raw {
                    libc::fexecve(
                        fd,
                        argv_ptrs.as_ptr() as *const *const libc::c_char,
                        envp_ptrs.as_ptr() as *const *const libc::c_char,
                    );
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // A just-written cache file can still be open for writing in a concurrently forking thread (its
        // child holds the descriptor until its own exec): exec then fails with ETXTBSY for a moment.
        let mut spawned = cmd.spawn();
        for _ in 0..40 {
            match &spawned {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(Duration::from_millis(25));
                    spawned = cmd.spawn();
                }
                _ => break,
            }
        }
        drop(cmd);
        #[cfg(target_os = "linux")]
        {
            drop(argv_c);
            drop(envp_c);
        }
        drop(wr);
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                note(
                    &mut last_err,
                    format!("could not start the supervisor: {e}"),
                );
                if is_override {
                    return Err(LaunchError::Fatal(JobError::Config(format!(
                        "ISH_JOB_SUPERVISOR could not be started: {e}"
                    ))));
                }
                continue;
            }
        };
        let pid = child.id();
        // Wait for readiness (up to 10 s in total). EOF without the byte means the supervisor failed to start.
        let ready = wait_ready(rd.as_raw_fd(), Duration::from_secs(10));
        #[cfg(test)]
        let ready = match cfg.test_hooks.late_ready {
            // As when the byte comes just after the wait.
            Some(late) => {
                std::thread::sleep(late);
                false
            }
            None => ready,
        };
        // This process still holds the read end, so the write meets no closed pipe (`SIGPIPE`).
        if ready && go_ahead(go_wr.as_raw_fd()) {
            // Unreaped (zombie included), so the pid is still its own.
            let start = procid::info(pid).map(|p| p.start).unwrap_or(0);
            // Reap the supervisor when it ends; after an ish restart it belongs to init.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(Launched {
                endpoint,
                pid,
                start,
            });
        }
        // Not ready: it was not told to go, so it has not started bash and never will: the command has not run.
        // It is our unreaped child, so the pid cannot have been reused.
        let _ = child.kill();
        let _ = child.wait();
        note(&mut last_err, "the supervisor did not become ready".into());
        if is_override {
            return Err(LaunchError::Fatal(JobError::Config(last_err)));
        }
    }
    // Nothing could be executed. EACCES-like failures are the documented fallback case.
    Err(LaunchError::Unavailable(last_err))
}

/// Tells the supervisor to start the shell, through the write end `fd` of the go pipe.
#[cfg(unix)]
fn go_ahead(fd: std::os::fd::RawFd) -> bool {
    loop {
        let n = unsafe { libc::write(fd, b"G".as_ptr().cast(), 1) };
        if n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return n == 1;
        }
    }
}

/// A pipe of the start handshake, both ends close-on-exec: a process another thread starts meanwhile inherits neither (the
/// supervisor's end is opened to exec in the supervisor only, in its `pre_exec`). Linux makes it so atomically.
#[cfg(unix)]
fn start_pipe() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    let made = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let made = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if made != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ends = unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    };
    #[cfg(not(target_os = "linux"))]
    for fd in fds {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(ends)
}

/// Waits until the readiness pipe delivers `R`, for at most `total`; a signal that interrupts the wait
/// resumes it with the time that is left.
/// Appends why one candidate failed, so the final reason names every candidate that was tried.
#[cfg(unix)]
fn note(all: &mut String, why: String) {
    if all.is_empty() {
        *all = why;
    } else {
        all.push_str("; ");
        all.push_str(&why);
    }
}

#[cfg(unix)]
fn wait_ready(fd: std::os::fd::RawFd, total: Duration) -> bool {
    let deadline = std::time::Instant::now() + total;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        // Round up so a sub-millisecond remainder does not become a zero-length poll.
        let ms = left.as_millis().saturating_add(1).min(i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, ms) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if n == 0 {
            continue; // the deadline check at the top decides
        }
        let mut b = [0u8; 1];
        let r = unsafe { libc::read(fd, b.as_mut_ptr().cast(), 1) };
        if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return r == 1 && b[0] == b'R';
    }
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(all(test, unix))]
pub(super) mod wait_ready_tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    extern "C" fn noop(_: libc::c_int) {}

    /// Delivers SIGUSR1 to the calling thread every 5 ms (handler installed without SA_RESTART, so a blocked
    /// poll returns EINTR) until dropped.
    pub(in crate::jobs) struct Interrupter {
        stop: Arc<AtomicBool>,
        h: Option<std::thread::JoinHandle<()>>,
    }
    impl Interrupter {
        pub(in crate::jobs) fn new() -> Self {
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = noop as *const () as usize;
                sa.sa_flags = 0;
                libc::sigemptyset(&mut sa.sa_mask);
                assert_eq!(libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()), 0);
            }
            let me = unsafe { libc::pthread_self() } as usize;
            let stop = Arc::new(AtomicBool::new(false));
            let s2 = stop.clone();
            let h = std::thread::spawn(move || {
                while !s2.load(Ordering::Relaxed) {
                    unsafe { libc::pthread_kill(me as libc::pthread_t, libc::SIGUSR1) };
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            Interrupter { stop, h: Some(h) }
        }
    }
    impl Drop for Interrupter {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.h.take() {
                let _ = h.join();
            }
        }
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    #[test]
    fn signals_during_the_wait_do_not_cancel_it() {
        let (rd, wr) = pipe();
        let _i = Interrupter::new();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            unsafe { libc::write(wr.as_raw_fd(), b"R".as_ptr().cast(), 1) };
            wr
        });
        assert!(wait_ready(rd.as_raw_fd(), Duration::from_secs(10)));
        drop(t.join().unwrap());
    }

    #[test]
    fn signals_do_not_extend_or_shorten_the_deadline() {
        let (rd, wr) = pipe();
        let _i = Interrupter::new();
        // A wait that each signal started again would still be waiting when this is written.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(40));
            unsafe { libc::write(wr.as_raw_fd(), b"R".as_ptr().cast(), 1) };
        });
        let t0 = std::time::Instant::now();
        assert!(!wait_ready(rd.as_raw_fd(), Duration::from_millis(400)));
        let e = t0.elapsed();
        assert!(
            e >= Duration::from_millis(390) && e < Duration::from_secs(30),
            "{e:?}"
        );
    }

    #[test]
    fn neither_end_of_the_readiness_pipe_is_inherited_by_other_processes() {
        let (rd, wr) = start_pipe().unwrap();
        for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC, "fd {fd}");
        }
    }

    #[test]
    fn eof_without_the_byte_is_not_ready() {
        let (rd, wr) = pipe();
        drop(wr);
        assert!(!wait_ready(rd.as_raw_fd(), Duration::from_secs(5)));
    }
}

// ───────────────────────────────── Windows ─────────────────────────────────

#[cfg(windows)]
pub(super) fn start(
    cfg: &JobsConfig,
    req: &CallRequest,
    key: &str,
    bglog: &Path,
    rotate: u64,
) -> Result<Launched, LaunchError> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    type Handle = *mut c_void;
    #[repr(C)]
    struct Sa {
        len: u32,
        desc: *mut c_void,
        inherit: i32,
    }
    #[repr(C)]
    struct StartupInfoExW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        dims: [u32; 7],
        flags: u32,
        show_window: u16,
        reserved2_len: u16,
        reserved2: *mut u8,
        stdin: Handle,
        stdout: Handle,
        stderr: Handle,
        attrs: *mut c_void,
    }
    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        pid: u32,
        tid: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(r: *mut Handle, w: *mut Handle, a: *mut Sa, size: u32) -> i32;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
        fn CloseHandle(h: Handle) -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *mut Sa,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attr: usize,
            value: *mut c_void,
            size: usize,
            prev: *mut c_void,
            ret: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            app: *const u16,
            cmdline: *mut u16,
            pattrs: *mut c_void,
            tattrs: *mut c_void,
            inherit: i32,
            flags: u32,
            env: *mut c_void,
            cwd: *const u16,
            si: *mut StartupInfoExW,
            pi: *mut ProcessInformation,
        ) -> i32;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn WriteFile(h: Handle, buf: *const u8, n: u32, done: *mut u32, ov: *mut c_void) -> i32;
    }
    /// One argument as the supervisor's C runtime splits its command line back into arguments.
    fn quote(arg: &std::ffi::OsStr) -> Vec<u16> {
        let arg: Vec<u16> = arg.encode_wide().collect();
        let special = |c: u16| b" \t\"\n".iter().any(|s| u16::from(*s) == c);
        if !arg.is_empty() && !arg.iter().any(|c| special(*c)) {
            return arg;
        }
        let (quote, slash) = (u16::from(b'"'), u16::from(b'\\'));
        let mut out = vec![quote];
        let mut slashes = 0;
        for c in arg {
            if c == slash {
                slashes += 1;
                continue;
            }
            let doubled = if c == quote { slashes * 2 + 1 } else { slashes };
            out.extend(std::iter::repeat_n(slash, doubled));
            out.push(c);
            slashes = 0;
        }
        out.extend(std::iter::repeat_n(slash, slashes * 2));
        out.push(quote);
        out
    }
    let exe = if let Some(p) = &cfg.supervisor_override {
        if !p.is_file() {
            return Err(LaunchError::Fatal(JobError::Config(format!(
                "ISH_JOB_SUPERVISOR={} is missing",
                p.display()
            ))));
        }
        p.clone()
    } else {
        if !embedded::available() || cfg.test_hooks.supervisor_unavailable {
            return Err(LaunchError::Unavailable(
                "no supervisor binary is embedded in this build".into(),
            ));
        }
        embedded::cache_file(cfg.cache_dir.as_deref())
            .map_err(|e| LaunchError::Unavailable(e.to_string()))?
    };
    let endpoint = format!(r"\\.\pipe\ish-{key}-{}", std::process::id());
    let (mut rd, mut wr): (Handle, Handle) = (std::ptr::null_mut(), std::ptr::null_mut());
    let mut sa = Sa {
        len: std::mem::size_of::<Sa>() as u32,
        desc: std::ptr::null_mut(),
        inherit: 1,
    };
    unsafe {
        if CreatePipe(&mut rd, &mut wr, &mut sa, 0) == 0 {
            return Err(LaunchError::Fatal(JobError::Launch(
                std::io::Error::last_os_error().to_string(),
            )));
        }
        SetHandleInformation(rd, 1, 0); // the read end is not inherited
    }
    // The go pipe: the supervisor starts the shell only once ish has written to it, so one ish gave up on never ran
    // the command.
    let (mut go_rd, mut go_wr): (Handle, Handle) = (std::ptr::null_mut(), std::ptr::null_mut());
    unsafe {
        if CreatePipe(&mut go_rd, &mut go_wr, &mut sa, 0) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(wr);
            CloseHandle(rd);
            return Err(LaunchError::Fatal(JobError::Launch(error.to_string())));
        }
        SetHandleInformation(go_wr, 1, 0); // the write end is not inherited
    }
    let mut args: Vec<std::ffi::OsString> = vec![
        "--id".into(),
        key.into(),
        "--socket".into(),
        endpoint.clone().into(),
        "--ready-fd".into(),
        (wr as usize).to_string().into(),
        "--go-fd".into(),
        (go_rd as usize).to_string().into(),
        "--out".into(),
        req.output_path.clone().into_os_string(),
        "--bglog".into(),
        bglog.as_os_str().to_owned(),
        "--rotate-bytes".into(),
        rotate.to_string().into(),
        "--term-grace-ms".into(),
        req.term_grace.as_millis().to_string().into(),
        "--call-command".into(),
        req.command.clone().into(),
    ];
    // The sandbox's limits, which the supervisor sets on the call's Job Object (each process's CPU time and
    // memory, as the Unix limits are each process's).
    if let Some(c) = req.cpu_seconds.filter(|c| *c > 0) {
        args.push("--rlimit-cpu".into());
        args.push(c.to_string().into());
    }
    if let Some(m) = req.memory_bytes.filter(|m| *m > 0) {
        args.push("--rlimit-as".into());
        args.push(m.to_string().into());
    }
    if req.strict_cpu {
        args.push("--rlimit-strict-cpu".into());
    }
    if req.strict_memory {
        args.push("--rlimit-strict-as".into());
    }
    if let Some(path) = &req.error_path {
        args.push("--err".into());
        args.push(path.clone().into_os_string());
    }
    if req.verbatim {
        args.push("--verbatim".into());
    }
    if let Some(t) = req.timeout {
        args.push("--timeout-ms".into());
        args.push(timeout_millis(t).to_string().into());
    }
    args.push("--cwd".into());
    args.push(req.cwd.clone().into_os_string());
    args.push("--".into());
    args.push(req.shell.clone().into_os_string());
    args.extend(req.shell_args.iter().map(std::ffi::OsString::from));
    let mut cmdline: Vec<u16> = quote(exe.as_os_str());
    for a in &args {
        cmdline.push(u16::from(b' '));
        cmdline.extend(quote(a));
    }
    cmdline.push(0);
    // The supervisor's environment as a Windows environment block (sorted by name, case ignored).
    let mut vars = supervisor_env(cfg, req);
    vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
    let mut env_block: Vec<u16> = Vec::new();
    for (k, v) in &vars {
        env_block.extend(k.encode_wide());
        env_block.push(u16::from(b'='));
        env_block.extend(v.encode_wide());
        env_block.push(0);
    }
    if env_block.is_empty() {
        env_block.push(0);
    }
    env_block.push(0);
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    // Started with an explicit list of the handles it inherits (its ends of the two pipes and `NUL` for its standard
    // handles): every other inheritable handle of this process (a runner's pipe on ish's stdout, another
    // child's pipe being started at the same moment) stays out of the supervisor and so of the jobs that
    // outlive ish.
    let spawned: Result<ProcessInformation, std::io::Error> = unsafe {
        let nul_name: Vec<u16> = "NUL".encode_utf16().chain(Some(0)).collect();
        let mut nul_sa = Sa {
            len: std::mem::size_of::<Sa>() as u32,
            desc: std::ptr::null_mut(),
            inherit: 1,
        };
        // GENERIC_READ | GENERIC_WRITE, shared read and write, OPEN_EXISTING.
        let nul = CreateFileW(
            nul_name.as_ptr(),
            0xC000_0000,
            3,
            &mut nul_sa,
            3,
            0,
            std::ptr::null_mut(),
        );
        if nul.is_null() || nul as isize == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            let mut inherit: [Handle; 3] = [nul, wr, go_rd];
            let mut size = 0usize;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
            let mut list_buf = vec![0u64; size / 8 + 1];
            let list = list_buf.as_mut_ptr() as *mut c_void;
            let mut result = if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            };
            if result.is_ok()
                && UpdateProcThreadAttribute(
                    list,
                    0,
                    0x0002_0002, // PROC_THREAD_ATTRIBUTE_HANDLE_LIST
                    inherit.as_mut_ptr() as *mut c_void,
                    std::mem::size_of_val(&inherit),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) == 0
            {
                result = Err(std::io::Error::last_os_error());
            }
            let outcome = result.and_then(|()| {
                let mut si: StartupInfoExW = std::mem::zeroed();
                si.cb = std::mem::size_of::<StartupInfoExW>() as u32;
                si.flags = 0x100; // STARTF_USESTDHANDLES
                si.stdin = nul;
                si.stdout = nul;
                si.stderr = nul;
                si.attrs = list;
                let mut pi: ProcessInformation = std::mem::zeroed();
                // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT |
                // CREATE_UNICODE_ENVIRONMENT
                let flags = 0x0000_0008 | 0x0000_0200 | 0x0800_0000 | 0x0008_0000 | 0x0000_0400;
                if CreateProcessW(
                    exe_w.as_ptr(),
                    cmdline.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    1,
                    flags,
                    env_block.as_mut_ptr() as *mut c_void,
                    std::ptr::null(),
                    &mut si,
                    &mut pi,
                ) == 0
                {
                    Err(std::io::Error::last_os_error())
                } else {
                    CloseHandle(pi.thread);
                    Ok(pi)
                }
            });
            DeleteProcThreadAttributeList(list);
            CloseHandle(nul);
            outcome
        }
    };
    let child = match spawned {
        Ok(child) => child,
        Err(e) => {
            unsafe {
                CloseHandle(wr);
                CloseHandle(rd);
                CloseHandle(go_rd);
                CloseHandle(go_wr);
            }
            // An override that cannot run is a configuration error, as on Unix, not a reason to do without.
            return Err(match &cfg.supervisor_override {
                Some(p) => LaunchError::Fatal(JobError::Config(format!(
                    "ISH_JOB_SUPERVISOR={} cannot be started: {e}",
                    p.display()
                ))),
                None => LaunchError::Unavailable(format!("could not start the supervisor: {e}")),
            });
        }
    };
    unsafe { CloseHandle(wr) };
    let pid = child.pid;
    // Up to 10 s, as on Unix.
    let ok = ready_or_ended(child.process, rd, Duration::from_secs(10));
    // The byte fits the empty pipe. Were it not written, closing the pipe would end the supervisor.
    let ok = ok && {
        let mut n = 0u32;
        unsafe { WriteFile(go_wr, b"G".as_ptr(), 1, &mut n, std::ptr::null_mut()) != 0 && n == 1 }
    };
    unsafe {
        CloseHandle(rd);
        CloseHandle(go_rd);
        CloseHandle(go_wr);
    }
    // Read through the child's own handle, before it is handed to the reaper.
    let start = procid::handle_creation_time(child.process as std::os::windows::io::RawHandle);
    let process = child.process as usize;
    std::thread::spawn(move || unsafe {
        WaitForSingleObject(process as Handle, 0xFFFF_FFFF);
        CloseHandle(process as Handle);
    });
    if ok {
        Ok(Launched {
            endpoint,
            pid,
            start,
        })
    } else if let Some(p) = &cfg.supervisor_override {
        Err(LaunchError::Fatal(JobError::Config(format!(
            "ISH_JOB_SUPERVISOR={} did not become ready",
            p.display()
        ))))
    } else {
        Err(LaunchError::Unavailable(
            "the supervisor did not become ready".into(),
        ))
    }
}

/// Whether the supervisor `process` reported ready through `rd` within `total`. One that did not is ended and
/// waited for: it was not told to start the shell, so ending it leaves nothing behind, and `process` is its own
/// handle, so it is this process that is ended.
#[cfg(windows)]
fn ready_or_ended(
    process: *mut std::ffi::c_void,
    rd: *mut std::ffi::c_void,
    total: Duration,
) -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn TerminateProcess(h: *mut c_void, code: u32) -> i32;
        fn WaitForSingleObject(h: *mut c_void, ms: u32) -> u32;
    }
    // A supervisor that has exited will never report: the write end alone does not say so, since a process
    // another thread started while it was inheritable may still hold it open.
    let ready = wait_ready_pipe(
        rd,
        total,
        || unsafe { WaitForSingleObject(process, 0) } == 0,
    );
    if !ready {
        unsafe {
            TerminateProcess(process, 1);
            WaitForSingleObject(process, 5_000);
        }
    }
    ready
}

/// Waits until the readiness pipe (its read end `rd`) delivers `R`, for at most `total`. The write end closed
/// without the byte (the supervisor failed) is not ready, and neither is a supervisor that is `gone` without
/// having written it.
#[cfg(windows)]
fn wait_ready_pipe(rd: *mut std::ffi::c_void, total: Duration, gone: impl Fn() -> bool) -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn PeekNamedPipe(
            h: *mut c_void,
            buf: *mut c_void,
            size: u32,
            read: *mut u32,
            avail: *mut u32,
            left: *mut u32,
        ) -> i32;
        fn ReadFile(h: *mut c_void, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> i32;
    }
    let deadline = std::time::Instant::now() + total;
    loop {
        // Asked before the look at the pipe: a byte written just before the exit is still found.
        let ended = gone();
        let mut avail = 0u32;
        let null = std::ptr::null_mut();
        if unsafe { PeekNamedPipe(rd, null, 0, null.cast(), &mut avail, null.cast()) } == 0 {
            return false;
        }
        if avail > 0 {
            let (mut b, mut n) = ([0u8; 1], 0u32);
            return unsafe { ReadFile(rd, b.as_mut_ptr(), 1, &mut n, std::ptr::null_mut()) } != 0
                && n == 1
                && b[0] == b'R';
        }
        if ended || std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(test, windows))]
mod wait_ready_pipe_tests {
    use super::*;
    use std::ffi::c_void;
    // `start` declares `CreatePipe` with its own attributes type; a null pointer is passed here.
    #[allow(clashing_extern_declarations)]
    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(r: *mut *mut c_void, w: *mut *mut c_void, a: *mut c_void, size: u32) -> i32;
        fn WriteFile(
            h: *mut c_void,
            buf: *const u8,
            n: u32,
            done: *mut u32,
            ov: *mut c_void,
        ) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    struct Pipe(*mut c_void, *mut c_void);
    impl Pipe {
        fn new() -> Pipe {
            let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
            assert_ne!(
                unsafe { CreatePipe(&mut r, &mut w, std::ptr::null_mut(), 0) },
                0
            );
            Pipe(r, w)
        }
        fn close_write(&mut self) {
            unsafe { CloseHandle(self.1) };
            self.1 = std::ptr::null_mut();
        }
    }
    impl Drop for Pipe {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
                if !self.1.is_null() {
                    CloseHandle(self.1);
                }
            }
        }
    }

    /// Runs the wait on a thread of its own, so a wait that does not end fails the test instead of hanging it.
    fn wait(p: &Pipe, total: Duration) -> Option<bool> {
        let rd = p.0 as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(wait_ready_pipe(rd as *mut c_void, total, || false));
        });
        rx.recv_timeout(total + Duration::from_secs(5)).ok()
    }

    #[test]
    fn a_supervisor_that_never_reports_ready_is_given_up_on_in_time() {
        let p = Pipe::new();
        let t0 = std::time::Instant::now();
        assert_eq!(wait(&p, Duration::from_millis(400)), Some(false));
        assert!(
            t0.elapsed() >= Duration::from_millis(390),
            "{:?}",
            t0.elapsed()
        );
    }

    /// A supervisor that does not report ready in time is ended, and one that does is left running.
    #[test]
    fn a_supervisor_that_never_reports_ready_is_ended() {
        use std::os::windows::io::AsRawHandle;
        let sleeper = || {
            std::process::Command::new("ping")
                .args(["-n", "60", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let p = Pipe::new();
        let mut never = sleeper();
        let handle = never.as_raw_handle();
        assert!(!ready_or_ended(handle, p.0, Duration::from_millis(300)));
        // Ended and waited for: its exit is there to read at once.
        assert_eq!(never.try_wait().unwrap().and_then(|s| s.code()), Some(1));

        let p = Pipe::new();
        let mut n = 0u32;
        assert_ne!(
            unsafe { WriteFile(p.1, b"R".as_ptr(), 1, &mut n, std::ptr::null_mut()) },
            0
        );
        let mut ready = sleeper();
        let handle = ready.as_raw_handle();
        let reported = ready_or_ended(handle, p.0, Duration::from_secs(5));
        let running = ready.try_wait().unwrap().is_none();
        ready.kill().unwrap();
        ready.wait().unwrap();
        assert!(reported && running, "{reported} {running}");
    }

    /// A supervisor that exited without reporting is given up on at once, also while the write end of the pipe
    /// is still open (held by another process that inherited it).
    #[test]
    fn a_supervisor_that_has_exited_is_not_waited_for() {
        use std::os::windows::io::AsRawHandle;
        let mut gone = std::process::Command::new("cmd")
            .args(["/c", "exit 3"])
            .spawn()
            .unwrap();
        gone.wait().unwrap();
        let p = Pipe::new();
        let t0 = std::time::Instant::now();
        assert!(!ready_or_ended(
            gone.as_raw_handle(),
            p.0,
            Duration::from_secs(60)
        ));
        assert!(t0.elapsed() < Duration::from_secs(20), "{:?}", t0.elapsed());
    }

    #[test]
    fn the_ready_byte_and_a_closed_pipe_are_told_apart() {
        let p = Pipe::new();
        let mut n = 0u32;
        assert_ne!(
            unsafe { WriteFile(p.1, b"R".as_ptr(), 1, &mut n, std::ptr::null_mut()) },
            0
        );
        assert_eq!(wait(&p, Duration::from_secs(5)), Some(true));
        let mut p = Pipe::new();
        p.close_write();
        assert_eq!(wait(&p, Duration::from_secs(5)), Some(false));
    }
}

#[cfg(all(test, unix))]
mod limit_tests {
    use super::*;

    /// A memory limit is applied where the OS can hold a process to it. Where it cannot (macOS), a limit the
    /// sandbox requires fails the call and says why, and one it does not require is left out and reported.
    #[test]
    fn a_memory_limit_the_os_cannot_apply_fails_the_call_only_when_required() {
        let of = |enforced, bytes, required| {
            memory_limit_where(enforced, bytes, required).map(|l| (l.apply, l.dropped))
        };
        for required in [false, true] {
            assert_eq!(
                of(true, Some(1 << 30), required).unwrap(),
                (Some(1 << 30), false)
            );
            for none in [None, Some(0)] {
                assert_eq!(of(true, none, required).unwrap(), (None, false));
                assert_eq!(of(false, none, required).unwrap(), (None, false));
            }
        }
        assert_eq!(of(false, Some(1 << 30), false).unwrap(), (None, true));
        let refused = of(false, Some(1 << 30), true).unwrap_err();
        assert_eq!(
            refused.to_string(),
            JobError::Launch(
                "could not apply the resource limits: macOS cannot limit a process's memory".into()
            )
            .to_string()
        );
    }
}

#[cfg(all(test, unix))]
mod socket_folder_tests {
    use super::*;

    const KEY: &str = "sf00000000000001";

    /// With no folder the socket can be made in, the supervisor is unavailable (the call runs under process-group
    /// control and says so), not a failed call.
    #[test]
    fn with_no_usable_socket_folder_the_supervisor_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        let chosen = runtime_dir_in(
            Some(&file.join("configured")),
            Some(file.join("xdg")),
            &file,
            &file,
            KEY,
        );
        match chosen {
            // Every folder tried is named with why it could not be used.
            Err(LaunchError::Unavailable(why)) => {
                for tried in ["configured", "xdg/ish", "a-file/ish-"] {
                    assert!(why.contains(tried), "{tried}: {why}");
                }
            }
            Err(LaunchError::Fatal(e)) => panic!("fatal: {e}"),
            Ok(p) => panic!("chose {}", p.display()),
        }
    }

    /// A socket folder that is a link is not used, and the folder it leads to is not changed: in a shared
    /// `$XDG_RUNTIME_DIR` another user can make `ish` a link to any folder of this user.
    #[test]
    fn a_socket_folder_that_is_a_link_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let temp = dir.path().join("t");
        std::fs::create_dir(&temp).unwrap();
        let shared = dir.path().join("x");
        std::fs::create_dir(&shared).unwrap();
        std::os::unix::fs::symlink(&theirs, shared.join("ish")).unwrap();
        std::os::unix::fs::symlink(&theirs, dir.path().join("configured")).unwrap();
        let chosen = runtime_dir_in(
            Some(&dir.path().join("configured")),
            Some(shared),
            &temp,
            &temp,
            KEY,
        );
        match chosen {
            Ok(p) => assert_eq!(p, temp.join(format!("ish-{}", uid()))),
            Err(_) => panic!("no folder chosen"),
        }
        let mode = std::fs::metadata(&theirs).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    /// Without `$XDG_RUNTIME_DIR` and with `/tmp` unusable, the per-user folder in the temp folder is used, with
    /// the same rule as `/tmp/ish-<uid>` (owner-only, this user's).
    #[test]
    fn the_per_user_temp_folder_is_the_last_socket_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        let temp = dir.path().join("t");
        std::fs::create_dir(&temp).unwrap();
        let chosen = runtime_dir_in(None, None, &file, &temp, KEY);
        let expected = temp.join(format!("ish-{}", uid()));
        match chosen {
            Ok(p) => assert_eq!(p, expected),
            Err(LaunchError::Unavailable(why)) => panic!("unavailable: {why}"),
            Err(LaunchError::Fatal(e)) => panic!("fatal: {e}"),
        }
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&expected).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[cfg(all(test, unix))]
mod launch_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The supervisor's start time is read while it is still ish's unreaped child: a supervisor that has
    /// already exited (and been reaped) by the time the caller looks still has its start time recorded.
    #[test]
    fn the_supervisors_start_time_is_read_before_it_can_be_reaped() {
        let dir = tempfile::tempdir().unwrap();
        // Reports ready, stays a moment, exits.
        let fake = dir.path().join("fake-supervisor");
        std::fs::write(
            &fake,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --ready-fd ] && fd=$2; shift; done\n\
             printf R > /dev/fd/$fd\nsleep 0.3\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = JobsConfig::new(dir.path().join("jobs"), false);
        cfg.supervisor_override = Some(fake);
        let short = PathBuf::from(format!("/tmp/ish-lt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&short);
        cfg.runtime_dir = Some(short.clone());
        let req = CallRequest::bash(
            "c1",
            "true",
            "/bin/sh",
            dir.path(),
            dir.path().join("c1.out"),
        );
        let launched = start(
            &cfg,
            &req,
            "lt00000000000001",
            &dir.path().join("c1.log"),
            1 << 20,
        );
        let _ = std::fs::remove_dir_all(&short);
        let launched = match launched {
            Ok(l) => l,
            Err(LaunchError::Unavailable(why)) => panic!("the fake supervisor started: {why}"),
            Err(LaunchError::Fatal(e)) => panic!("the fake supervisor started: {e}"),
        };
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while procid::start_time(launched.pid).is_some() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            procid::start_time(launched.pid),
            None,
            "it exited and was reaped"
        );
        assert_ne!(
            launched.start, 0,
            "its start time was recorded while it ran"
        );
    }
}

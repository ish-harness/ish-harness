//! Starting one per-call supervisor: runtime folder and socket, readiness pipe, executable source.

use super::embedded;
#[cfg(unix)]
use super::embedded::Candidate;
use super::*;
#[cfg(unix)]
use std::process::Command;
use std::process::Stdio;

pub(super) struct Launched {
    pub endpoint: String,
    pub pid: u32,
    /// The supervisor's start time, read while it was still an unreaped child (so its pid was its own).
    pub start: u64,
}

/// The supervisor's environment: the request's, without any `ISH_SUPERVISOR_` setting (the supervisor's test
/// switches, which only `test_hooks.supervisor_env` may set), then the test hooks.
fn supervisor_env(cfg: &JobsConfig, req: &CallRequest) -> Vec<(OsString, OsString)> {
    let mut vars: Vec<(OsString, OsString)> = req
        .env
        .iter()
        .filter(|(k, _)| !k.to_string_lossy().starts_with("ISH_SUPERVISOR_"))
        .cloned()
        .collect();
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

/// `$XDG_RUNTIME_DIR/ish/` or `/tmp/ish-<uid>/`, mode 0700; the long-path case uses `/tmp/ish-<uid>/`.
#[cfg(unix)]
pub(super) fn runtime_dir(configured: Option<&Path>, key: &str) -> Result<PathBuf, JobError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    // Short socket paths: `/tmp` itself, not the (long, on macOS) temp folder.
    let tmp = crate::os_sandbox::per_user_root_in(Path::new("/tmp"), uid());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = configured {
        candidates.push(p.to_path_buf());
    }
    if let Some(x) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(x).join("ish"));
    }
    candidates.push(tmp.clone());
    let mut last = String::new();
    for dir in candidates {
        // The socket path must fit sun_path (104 bytes on macOS, 108 on Linux).
        if dir.join(key).as_os_str().len() > 100 {
            continue;
        }
        if dir == tmp {
            // The per-user folder in the shared `/tmp`: the one rule for it.
            match crate::private::ensure_user_dir(&dir, uid()) {
                Ok(()) => return Ok(dir),
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            }
        }
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir);
        if let Err(e) = made {
            last = e.to_string();
            continue;
        }
        match std::fs::metadata(&dir) {
            Ok(m) if m.uid() == uid() => {
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                return Ok(dir);
            }
            Ok(_) => last = format!("{} is not owned by this user", dir.display()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(JobError::Launch(format!(
        "no usable runtime folder for the supervisor socket: {last}"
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
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let dir = runtime_dir(cfg.runtime_dir.as_deref(), key).map_err(LaunchError::Fatal)?;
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
    if req.strict_limits {
        args.push("--rlimit-strict".into());
    }
    if let Some(t) = req.timeout {
        args.push("--timeout-ms".into());
        args.push((t.as_millis().max(1) as u64).to_string().into());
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
        match embedded::cache_file(cfg.cache_dir.as_deref()) {
            Ok(p) => candidates.push(Candidate::File(p)),
            Err(_) if !candidates.is_empty() => {}
            Err(e) => {
                return Err(LaunchError::Unavailable(format!(
                    "could not write the supervisor to the cache folder: {e}"
                )))
            }
        }
    }

    let mut last_err = String::new();
    for cand in candidates {
        // Readiness pipe: the supervisor writes a byte once its socket listens, before it starts bash.
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(LaunchError::Fatal(JobError::Launch(
                std::io::Error::last_os_error().to_string(),
            )));
        }
        unsafe { libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC) };
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

        let mut full_args = args.clone();
        full_args.push("--ready-fd".into());
        full_args.push(wr.as_raw_fd().to_string().into());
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
            Candidate::File(p) => {
                if cfg.test_hooks.supervisor_unexecutable {
                    return Err(LaunchError::Unavailable(
                        "supervisor file is not executable (test hook)".into(),
                    ));
                }
                if !is_executable(p) {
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
        // The readiness descriptor survives exec in the supervisor only.
        let wfd = wr.as_raw_fd();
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
        if ready {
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
        // Not ready: it has not started bash yet, so ending it leaves nothing behind. It is our unreaped
        // child, so the pid cannot have been reused.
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
mod wait_ready_tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    extern "C" fn noop(_: libc::c_int) {}

    /// Delivers SIGUSR1 to the calling thread every 5 ms (handler installed without SA_RESTART, so a blocked
    /// poll returns EINTR) until dropped.
    struct Interrupter {
        stop: Arc<AtomicBool>,
        h: Option<std::thread::JoinHandle<()>>,
    }
    impl Interrupter {
        fn new() -> Self {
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
        let (rd, _wr) = pipe();
        let _i = Interrupter::new();
        let t0 = std::time::Instant::now();
        assert!(!wait_ready(rd.as_raw_fd(), Duration::from_millis(400)));
        let e = t0.elapsed();
        assert!(
            e >= Duration::from_millis(390) && e < Duration::from_millis(1500),
            "{e:?}"
        );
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
    use std::os::windows::process::CommandExt;
    type Handle = *mut c_void;
    #[repr(C)]
    struct Sa {
        len: u32,
        desc: *mut c_void,
        inherit: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(r: *mut Handle, w: *mut Handle, a: *mut Sa, size: u32) -> i32;
        fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
        fn ReadFile(h: Handle, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> i32;
        fn CloseHandle(h: Handle) -> i32;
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
    let mut cmd = std::process::Command::new(&exe);
    cmd.args([
        "--id",
        key,
        "--socket",
        &endpoint,
        "--ready-fd",
        &(wr as usize).to_string(),
    ]);
    cmd.arg("--out")
        .arg(&req.output_path)
        .arg("--bglog")
        .arg(bglog);
    cmd.args([
        "--rotate-bytes",
        &rotate.to_string(),
        "--term-grace-ms",
        &req.term_grace.as_millis().to_string(),
    ]);
    cmd.arg("--call-command").arg(&req.command);
    if let Some(t) = req.timeout {
        cmd.args(["--timeout-ms", &(t.as_millis().max(1) as u64).to_string()]);
    }
    cmd.arg("--cwd").arg(&req.cwd);
    cmd.arg("--").arg(&req.shell).args(&req.shell_args);
    let vars = supervisor_env(cfg, req);
    cmd.env_clear().envs(vars.iter().map(|(k, v)| (k, v)));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000); // DETACHED_PROCESS | NEW_PROCESS_GROUP | NO_WINDOW
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            unsafe {
                CloseHandle(wr);
                CloseHandle(rd);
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
    let pid = child.id();
    let mut b = [0u8; 1];
    let mut n = 0u32;
    let ok = unsafe { ReadFile(rd, b.as_mut_ptr(), 1, &mut n, std::ptr::null_mut()) } != 0
        && n == 1
        && b[0] == b'R';
    unsafe { CloseHandle(rd) };
    // Read through the child's own handle, before it is handed to the reaper.
    let start = {
        use std::os::windows::io::AsRawHandle;
        procid::handle_creation_time(child.as_raw_handle())
    };
    std::thread::spawn(move || {
        let _ = child.wait();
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

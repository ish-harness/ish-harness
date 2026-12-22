//! Process-group-only control, used when the supervisor cannot be started (for example a `noexec` cache
//! folder with `memfd_create` blocked).
//!
//! Kept: a job is the call's process group, so processes that stay in it are listed, ended by `end_job`,
//! end-all and session close, and stopped by a timeout. Lost: a process that leaves the group (`setsid`,
//! its own group) is untracked and survives everything; after an ish restart no earlier job can be
//! reattached; the supervisor's pipe reader is ish itself, so background output stops being collected when
//! ish exits (writers then get `SIGPIPE`); there is no cgroup, and group signals use the group id while the
//! leader is an unreaped child only.

use super::procid;
use super::*;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub(super) struct Done {
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub pgid: u32,
    pub bash_pid: u32,
    pub stopped: Vec<(u32, String)>,
    /// Roots of the processes still in the group after the shell returned: (pid, start, parent chain members).
    pub live: Vec<procid::ProcInfo>,
}

pub(super) fn run(
    req: &CallRequest,
    bglog: &Path,
    rotate: u64,
    cancel: Arc<AtomicU8>,
) -> Result<Done, JobError> {
    let (r, w) = pipe().map_err(|e| JobError::Launch(e.to_string()))?;
    let w2 = w.try_clone().map_err(|e| JobError::Launch(e.to_string()))?;
    let mut cmd = Command::new(&req.shell);
    cmd.args(&req.shell_args)
        .env_clear()
        .envs(req.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&req.cwd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(w))
        .stderr(Stdio::from(w2));
    let (cpu, mem) = (req.cpu_seconds, req.memory_bytes);
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            if let Some(c) = cpu.filter(|c| *c > 0) {
                let l = libc::rlimit {
                    rlim_cur: c as libc::rlim_t,
                    rlim_max: c as libc::rlim_t,
                };
                libc::setrlimit(libc::RLIMIT_CPU, &l);
            }
            if let Some(m) = mem.filter(|m| *m > 0) {
                let l = libc::rlimit {
                    rlim_cur: m as libc::rlim_t,
                    rlim_max: m as libc::rlim_t,
                };
                libc::setrlimit(libc::RLIMIT_AS, &l);
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| JobError::Launch(format!("could not start {}: {e}", req.shell.display())))?;
    drop(cmd);
    let bash_pid = child.id();
    let pgid = bash_pid;
    // Once bash is reaped its pid (the group id) can be reused: later group scans count only processes that
    // started no earlier than bash.
    let bash_start = procid::start_time(bash_pid).unwrap_or(0);
    let members_of = move |pgid: u32| -> Vec<procid::ProcInfo> {
        procid::group_members(pgid)
            .into_iter()
            .filter(|p| p.start >= bash_start)
            .collect()
    };

    // Reader: the call's output file until the call returns, then the rotated background log.
    let returned = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicBool::new(false));
    let out_path = req.output_path.clone();
    let bg_path = bglog.to_path_buf();
    {
        let (returned, acked) = (returned.clone(), acked.clone());
        std::thread::spawn(move || {
            let mut file = crate::private::create_file(&out_path).ok();
            let mut bg = BgLog::new(bg_path, rotate);
            let mut src = File::from(r);
            let mut buf = vec![0u8; 65536];
            loop {
                let mut pfd = libc::pollfd {
                    fd: src.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let n = unsafe { libc::poll(&mut pfd, 1, 25) };
                if n == 0 {
                    if returned.load(Ordering::SeqCst) && file.is_some() {
                        file = None;
                        acked.store(true, Ordering::SeqCst);
                    }
                    continue;
                }
                match src.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        acked.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(k) => match file.as_mut() {
                        Some(f) => {
                            let _ = f.write_all(&buf[..k]);
                        }
                        None => bg.write(&buf[..k]),
                    },
                }
            }
        });
    }

    let started = std::time::Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut term_at: Option<std::time::Instant> = None;
    let mut killed = false;
    let mut stopped: Vec<(u32, String)> = Vec::new();
    let shell = shell_line(req);
    let exit_status;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_status = st;
                break;
            }
            Ok(None) => {}
            Err(e) => return Err(JobError::Launch(e.to_string())),
        }
        let stop_requested = cancel.load(Ordering::SeqCst) != 0;
        if !timed_out && !cancelled {
            if stop_requested {
                cancelled = true;
            } else if req.timeout.map(|t| started.elapsed() >= t).unwrap_or(false) {
                timed_out = true;
            }
            if timed_out || cancelled {
                // Group signal while bash, the leader, is an unreaped child: the group id cannot be reused.
                unsafe { libc::killpg(pgid as i32, libc::SIGTERM) };
                for p in procid::group_members(pgid)
                    .into_iter()
                    .filter(|p| p.pid != bash_pid)
                {
                    let command = shown_command(p.pid, &shell, &req.command)
                        .map(|c| c.0)
                        .unwrap_or_default();
                    stopped.push((p.pid, command));
                }
                term_at = Some(std::time::Instant::now());
            }
        }
        if let Some(t) = term_at {
            if !killed && t.elapsed() >= req.term_grace {
                killed = true;
                unsafe { libc::killpg(pgid as i32, libc::SIGKILL) };
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    use std::os::unix::process::ExitStatusExt;
    let (exit, signal) = (exit_status.code(), exit_status.signal());
    // After a timeout, finish ending the group (bash is reaped now: signal each member by identity).
    if timed_out || cancelled {
        let deadline = std::time::Instant::now() + req.term_grace + Duration::from_secs(2);
        loop {
            let members: Vec<_> = members_of(pgid);
            if members.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            let sig = if killed
                || term_at
                    .map(|t| t.elapsed() >= req.term_grace)
                    .unwrap_or(false)
            {
                libc::SIGKILL
            } else {
                libc::SIGTERM
            };
            for m in members {
                procid::signal_if_same(m.pid, m.start, sig);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let live = members_of(pgid);
    returned.store(true, Ordering::SeqCst);
    for _ in 0..100 {
        if acked.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(Done {
        exit,
        signal,
        timed_out,
        cancelled,
        pgid,
        bash_pid,
        stopped,
        live,
    })
}

/// Rotating background log (the one documented exception to "nothing is discarded").
pub(super) struct BgLog {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    rotate: u64,
}

impl BgLog {
    pub fn new(path: PathBuf, rotate: u64) -> Self {
        BgLog {
            path,
            file: None,
            written: 0,
            rotate,
        }
    }
    pub fn write(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.file.is_none() {
                if let Some(d) = self.path.parent() {
                    let _ = crate::private::create_dir_all(d);
                }
                self.file = crate::private::append_file(&self.path).ok();
                self.written = self
                    .file
                    .as_ref()
                    .and_then(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
                if self.file.is_none() {
                    return;
                }
            }
            if self.written >= self.rotate {
                self.file = None;
                let mut prev = self.path.clone().into_os_string();
                prev.push(".1");
                let _ = std::fs::rename(&self.path, PathBuf::from(prev));
                self.written = 0;
                continue;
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
}

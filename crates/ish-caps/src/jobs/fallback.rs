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
use std::process::Stdio;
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
    /// Why the call's output file does not hold all the output, when it could not be opened or written.
    pub output_error: Option<String>,
}

/// Set in the OS error a refused limit gives the starting shell, so it is told from a failure to start the shell.
const LIMIT_REFUSED: i32 = 1 << 30;

/// The error of the `setrlimit` that just failed, marked as a refused limit.
fn limit_refused() -> std::io::Error {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    std::io::Error::from_raw_os_error(LIMIT_REFUSED | code)
}

pub(super) fn run(
    req: &CallRequest,
    bglog: &Path,
    rotate: u64,
    cancel: Arc<AtomicU8>,
    hooks: &TestHooks,
) -> Result<Done, JobError> {
    let failed = |e: std::io::Error| JobError::Launch(e.to_string());
    let (r, w) = pipe().map_err(failed)?;
    let mut pipes = vec![(r, req.output_path.clone())];
    let w2 = match &req.error_path {
        None => w.try_clone().map_err(failed)?,
        Some(path) => {
            let (r, w) = pipe().map_err(failed)?;
            pipes.push((r, path.clone()));
            w
        }
    };
    let policy = req.confinement.as_ref().map(|c| c.policy());
    let mut cmd = crate::confine::confined_command(policy, &req.shell, &req.shell_args, &req.cwd)
        .map_err(JobError::Launch)?;
    let mut env = req.env.clone();
    crate::shell::read_bytes_as_written(&mut env);
    cmd.env_clear().envs(env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(w))
        .stderr(Stdio::from(w2));
    let (cpu, mem) = (req.cpu_seconds, req.memory_bytes);
    let (strict_cpu, strict_memory) = (req.strict_cpu, req.strict_memory);
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            // A limit the sandbox requires (strict) that cannot be set fails the call, as under the supervisor.
            if let Some(c) = cpu.filter(|c| *c > 0) {
                let l = libc::rlimit {
                    rlim_cur: c as libc::rlim_t,
                    rlim_max: c as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_CPU, &l) != 0 && strict_cpu {
                    return Err(limit_refused());
                }
            }
            if let Some(m) = mem.filter(|m| *m > 0) {
                let l = libc::rlimit {
                    rlim_cur: m as libc::rlim_t,
                    rlim_max: m as libc::rlim_t,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &l) != 0 && strict_memory {
                    return Err(limit_refused());
                }
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| match e.raw_os_error() {
        // The same text as under the supervisor.
        Some(code) if code & LIMIT_REFUSED != 0 => JobError::Launch(format!(
            "could not apply the resource limits: {}",
            std::io::Error::from_raw_os_error(code & !LIMIT_REFUSED)
        )),
        _ => JobError::Launch(
            crate::confine::start_error(&e)
                .unwrap_or_else(|| format!("could not start {}: {e}", req.shell.display())),
        ),
    })?;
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

    // Readers: the call's output files until the call returns, then the rotated background log.
    let returned = Arc::new(AtomicBool::new(false));
    let output_error = Arc::new(std::sync::Mutex::new(None::<String>));
    let bg = Arc::new(std::sync::Mutex::new(BgLog::new(
        bglog.to_path_buf(),
        rotate,
    )));
    let acked: Vec<_> = pipes
        .into_iter()
        .map(|(r, path)| read_output(r, path, &bg, &returned, &output_error, hooks))
        .collect();

    let started = std::time::Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut term_at: Option<std::time::Instant> = None;
    let mut killed = false;
    let mut stopped: Vec<(u32, String)> = Vec::new();
    let shell = shell_line(req);
    let exit_status: Option<std::process::ExitStatus>;
    loop {
        if let Some(ended) = shell_ended(child.try_wait())? {
            exit_status = ended;
            break;
        }
        let stop_requested = cancel.load(Ordering::SeqCst) != 0;
        if !timed_out && !cancelled {
            if stop_requested {
                cancelled = true;
            } else if req.timeout.map(|t| started.elapsed() >= t).unwrap_or(false) {
                timed_out = true;
            }
            if timed_out || cancelled {
                signal_group(bash_pid, bash_start, libc::SIGTERM);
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
                signal_group(bash_pid, bash_start, libc::SIGKILL);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    use std::os::unix::process::ExitStatusExt;
    let (exit, signal) = (
        exit_status.and_then(|s| s.code()),
        exit_status.and_then(|s| s.signal()),
    );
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
    // Each reader says when it holds no more of the call's output. There is no time limit: what it still has to
    // take is what the pipe held, so a background process that keeps the pipe open does not hold the call.
    for acked in acked {
        if acked.recv().is_err() {
            output_error.lock().unwrap().get_or_insert_with(|| {
                "a reader of the command's output stopped before taking all of it".into()
            });
        }
    }
    let output_error = output_error.lock().unwrap().take();
    Ok(Done {
        exit,
        signal,
        timed_out,
        cancelled,
        pgid,
        bash_pid,
        stopped,
        live,
        output_error,
    })
}

/// Copies what comes from `src`, one of the call's pipes, to `out_path` until the call has `returned`, and to the
/// background log after that. A message is sent once the file holds all of the call's output, or once it is
/// recorded in `output_error` why it cannot.
fn read_output(
    src: OwnedFd,
    out_path: PathBuf,
    bg: &Arc<std::sync::Mutex<BgLog>>,
    returned: &Arc<AtomicBool>,
    output_error: &Arc<std::sync::Mutex<Option<String>>>,
    hooks: &TestHooks,
) -> std::sync::mpsc::Receiver<()> {
    let (acked, done) = std::sync::mpsc::channel();
    let (bg, returned) = (bg.clone(), returned.clone());
    let output_error = output_error.clone();
    let (stall, unreadable) = (hooks.output_stall, hooks.output_unreadable);
    let mut stalls = stall.is_some() || unreadable;
    std::thread::spawn(move || {
        // The first failure to open or write the output file, in the supervisor's words.
        let failed = |e: std::io::Error| {
            output_error.lock().unwrap().get_or_insert_with(|| {
                format!(
                    "the output could not be written to {}: {e}",
                    out_path.display()
                )
            });
        };
        let mut file = crate::private::create_file(&out_path).map_err(failed).ok();
        let mut in_call = true;
        let mut src = File::from(src);
        let mut buf = vec![0u8; 65536];
        // Once the call has returned: the bytes that were in the pipe at that moment, which are still the
        // call's output. Looked at on every turn, so a job that never stops printing does not hold the call.
        let mut left: Option<usize> = None;
        loop {
            if stalls {
                if !returned.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                stalls = false;
                std::thread::sleep(stall.unwrap_or_default());
                if unreadable {
                    // A descriptor that cannot be read from in place of the pipe.
                    if let Ok(broken) = File::options().write(true).open("/dev/null") {
                        src = broken;
                    }
                }
            }
            if in_call && left.is_none() && returned.load(Ordering::SeqCst) {
                let mut waiting: libc::c_int = 0;
                let asked = unsafe { libc::ioctl(src.as_raw_fd(), libc::FIONREAD, &mut waiting) };
                left = Some(in_pipe(asked, waiting));
            }
            if in_call && left == Some(0) {
                in_call = false;
                file = None;
                let _ = acked.send(());
            }
            let mut pfd = libc::pollfd {
                fd: src.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, 25) };
            if n == 0 {
                left = after_quiet(left);
                continue;
            }
            // (a failed `poll` is not followed by a `read`, which would wait on an empty pipe)
            let read = match n {
                1.. => src.read(&mut buf),
                _ => Err(std::io::Error::last_os_error()),
            };
            match read {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if in_call {
                        output_error.lock().unwrap().get_or_insert_with(|| {
                            format!(
                                "the output of the command could not be read for {}: {e}",
                                out_path.display()
                            )
                        });
                    }
                    let _ = acked.send(());
                    break;
                }
                Ok(0) => {
                    let _ = acked.send(());
                    break;
                }
                Ok(k) => {
                    let calls = call_share(in_call, &mut left, k);
                    if let Some(Err(e)) = file.as_mut().map(|f| f.write_all(&buf[..calls])) {
                        failed(e);
                    }
                    if calls < k {
                        bg.lock().unwrap().write(&buf[calls..k]);
                    }
                }
            }
        }
    });
    done
}

/// Signals the process group of the shell (`bash_pid`, started at `bash_start`), the group's leader. While the
/// shell is there, running or unreaped, its pid is the group's id and no other group's, so `killpg` reaches the
/// whole group at once. Otherwise the id can be another group's by now, and each member is signalled by its
/// identity.
fn signal_group(bash_pid: u32, bash_start: u64, sig: i32) {
    if group_id_is_held(
        kernel_reaps_children(),
        procid::start_time(bash_pid),
        bash_start,
    ) {
        unsafe { libc::killpg(bash_pid as i32, sig) };
        return;
    }
    for m in procid::group_members(bash_pid) {
        if m.start >= bash_start {
            procid::signal_if_same(m.pid, m.start, sig);
        }
    }
}

/// Whether the shell's pid is sure to stay its own for a `killpg`: the process with that pid is the shell, and
/// no one but this call can reap it.
fn group_id_is_held(kernel_reaps: bool, now: Option<u64>, bash_start: u64) -> bool {
    !kernel_reaps && now == Some(bash_start)
}

/// Whether the kernel reaps this process's children the moment they end (the host ignores `SIGCHLD`, or asked
/// for no zombies): a child's pid can then be reused at any time after it ends.
fn kernel_reaps_children() -> bool {
    let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut now) } == 0;
    read && (now.sa_sigaction == libc::SIG_IGN || now.sa_flags & libc::SA_NOCLDWAIT != 0)
}

/// What a look at the shell (`try_wait`) says: still running (`None`), or ended, with its status. The status is
/// unknown (`Some(None)`) when someone else reaped the shell (`ECHILD`: a host that ignores `SIGCHLD` has the
/// kernel reap its children): it has ended all the same, as under the supervisor.
fn shell_ended(
    look: std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<Option<Option<std::process::ExitStatus>>, JobError> {
    match look {
        Ok(running_or_status) => Ok(running_or_status.map(Some)),
        Err(e) if e.raw_os_error() == Some(libc::ECHILD) => Ok(Some(None)),
        Err(e) => Err(JobError::Launch(e.to_string())),
    }
}

/// The bytes waiting in the pipe, from what `FIONREAD` returned (`asked`) and counted. When it cannot say, up
/// to the largest pipe buffer an unprivileged process can set, as under the supervisor: the call's last output
/// is not taken for a background process's.
fn in_pipe(asked: libc::c_int, waiting: libc::c_int) -> usize {
    if asked == 0 {
        waiting.max(0) as usize
    } else {
        1 << 20
    }
}

/// What is still to be read of the call's share (`left`, set once the call returned) after the pipe was found
/// empty: none. Without this a share that was overestimated (`FIONREAD` could not say) would stay open, and
/// later background output would go into the finished call's file.
fn after_quiet(left: Option<usize>) -> Option<usize> {
    left.map(|_| 0)
}

/// How many of the `read` bytes just taken from the pipe are the call's output: all of them while the call
/// runs, the first `left` (what was in the pipe when it returned, counted down here) after that, and none once
/// the call's output is closed. The rest goes to the background log.
fn call_share(in_call: bool, left: &mut Option<usize>, read: usize) -> usize {
    match left {
        _ if !in_call => 0,
        None => read,
        Some(left) => {
            let share = read.min(*left);
            *left -= share;
            share
        }
    }
}

/// Rotating background log (the one documented exception to "nothing is discarded").
pub(crate) struct BgLog {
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
                super::output::settle(&self.path);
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
                // The old file stays open until the new one is: one of the two always says that the log
                // is still written.
                let _old = self.file.take();
                super::output::rotate(&self.path, self.written);
                self.file = crate::private::append_file(&self.path).ok();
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
}

#[cfg(test)]
mod tests {
    use super::{after_quiet, call_share, group_id_is_held, in_pipe, shell_ended, signal_group};
    use crate::jobs::procid;

    /// A shell someone else reaped has ended, with no status; any other failure to look at it is an error.
    #[test]
    fn a_shell_that_was_reaped_by_someone_else_has_ended() {
        use std::os::unix::process::ExitStatusExt;
        let echild = || std::io::Error::from_raw_os_error(libc::ECHILD);
        assert!(matches!(shell_ended(Err(echild())), Ok(Some(None))));
        assert!(matches!(shell_ended(Ok(None)), Ok(None)));
        let seven = std::process::ExitStatus::from_raw(7 << 8);
        assert!(
            matches!(shell_ended(Ok(Some(seven))), Ok(Some(Some(status))) if status.code() == Some(7))
        );
        let other = std::io::Error::from_raw_os_error(libc::EINVAL);
        assert!(shell_ended(Err(other)).is_err());
    }

    /// While the call runs all output is its own; once it has returned, what was in the pipe then, and no more.
    #[test]
    fn the_calls_share_of_the_output_ends_with_what_was_in_the_pipe_when_it_returned() {
        let mut left = None;
        assert_eq!(call_share(true, &mut left, 100), 100);
        let mut left = Some(150);
        assert_eq!(call_share(true, &mut left, 100), 100);
        assert_eq!(call_share(true, &mut left, 100), 50);
        assert_eq!(left, Some(0));
        assert_eq!(call_share(true, &mut left, 100), 0);
        assert_eq!(call_share(false, &mut None, 100), 0);
    }

    /// `killpg` is used only while the shell's pid cannot have become another group's.
    #[test]
    fn a_group_is_signalled_by_its_id_only_while_the_shell_holds_it() {
        assert!(group_id_is_held(false, Some(7), 7));
        assert!(!group_id_is_held(true, Some(7), 7), "the kernel reaps");
        assert!(!group_id_is_held(false, Some(8), 7), "another process");
        assert!(!group_id_is_held(false, None, 7), "gone");
    }

    /// A group whose leader is not the recorded shell (its id was reused) is left alone.
    #[test]
    fn a_group_that_is_no_longer_the_shells_is_not_signalled() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let start = procid::start_time(other.id()).unwrap();
        // As if the shell had started later than this group's members and its pid were this group's id.
        signal_group(other.id(), start + 1_000_000, libc::SIGKILL);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let spared = other.try_wait().unwrap().is_none();
        signal_group(other.id(), start, libc::SIGKILL);
        assert_eq!(other.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(spared);
    }

    #[test]
    fn a_pipe_that_cannot_be_asked_may_still_hold_the_calls_output() {
        assert_eq!(in_pipe(0, 17), 17);
        assert_eq!(in_pipe(0, 0), 0);
        assert_eq!(in_pipe(-1, 0), 1 << 20);
    }

    #[test]
    fn an_empty_pipe_holds_no_more_of_the_calls_output() {
        assert_eq!(after_quiet(Some(1 << 20)), Some(0));
        assert_eq!(after_quiet(None), None, "the call has not returned");
    }
}

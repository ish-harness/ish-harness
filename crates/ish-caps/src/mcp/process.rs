//! The operating-system process behind a stdio MCP server.
//!
//! The server is started in a container this client owns, so that ending it also ends whatever it
//! started (a server launched through `npx` or `uvx` runs as a grandchild of the client): its own
//! process group on Unix, a Job Object that kills its processes when closed on Windows. Its stderr
//! is read continuously into a small ring, so a server that logs never blocks on a full pipe and an
//! error can still quote the end of what it printed.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

/// The command that starts a stdio MCP server: `command[0]` with the rest as its arguments, in
/// `cwd`. Its environment is what any child of ish inherits when not isolated
/// ([`crate::shell::child_environment`], B.0): the allowlist (PATH, HOME, toolchain variables and,
/// on Windows, the profile and system folders node and Python need) without ish's provider
/// credentials; the server spec's own `env` is added last and wins. Proxy variables are not on the
/// allowlist (a proxy URL can hold a password): a server that needs them gets them through `env`.
/// On Windows a program named without an extension is found as `cmd.exe` finds it
/// ([`find_program`]), so `npx` and `uvx` (`.cmd` shims) start as they do on Unix; the standard
/// library runs a `.cmd` or `.bat` file through `cmd.exe`, quoting its arguments safely. A name
/// that is not found is refused when the server is started ([`ServerProcess::spawn`]) rather
/// than left to the standard library's own search, which would also try relative PATH entries.
/// A relative program with a folder (`./server`, `bin/server`) is taken relative to `cwd` (ish's
/// folder when there is none) on every platform, and started by its absolute path.
pub(crate) fn server_command(
    command: &[String],
    cwd: Option<String>,
    env: Option<std::collections::HashMap<String, String>>,
) -> tokio::process::Command {
    server_command_in(&crate::shell::process_environment(), command, cwd, env)
}

/// [`server_command`] with `host` as the process environment.
fn server_command_in(
    host: &std::collections::BTreeMap<String, String>,
    command: &[String],
    cwd: Option<String>,
    env: Option<std::collections::HashMap<String, String>>,
) -> tokio::process::Command {
    let mut vars: Vec<(String, String)> = crate::shell::child_environment(host, false, &[], &[])
        .into_iter()
        .collect();
    let mut spec: Vec<(String, String)> = env.unwrap_or_default().into_iter().collect();
    spec.sort();
    for (name, value) in spec {
        vars.retain(|(existing, _)| !crate::shell::same_variable(existing, &name));
        vars.push((name, value));
    }
    let lookup = |wanted: &str| {
        vars.iter()
            .find(|(name, _)| crate::shell::same_variable(name, wanted))
            .map(|(_, value)| value.as_str())
    };
    let given = std::path::Path::new(&command[0]);
    let has_folder = command[0].contains('/') || (cfg!(windows) && command[0].contains('\\'));
    let program: std::path::PathBuf = if has_folder && given.is_relative() {
        match std::env::current_dir() {
            Ok(here) => here.join(cwd.as_deref().unwrap_or("")).join(given),
            Err(_) => given.to_path_buf(),
        }
    } else {
        given.to_path_buf()
    };
    let program = if cfg!(windows) {
        find_program(
            &program.to_string_lossy(),
            lookup("PATH"),
            lookup("PATHEXT"),
        )
        .unwrap_or(program)
    } else {
        program
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&command[1..]);
    cmd.env_clear();
    cmd.envs(vars);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd
}

/// Windows' program lookup, as `cmd.exe` does it: a name without a folder is looked for in each
/// folder of `path` in order; in a folder, the name itself when it already ends in one of the
/// `pathext` extensions, else the name with each extension in turn (`.COM;.EXE;.BAT;.CMD` when
/// `pathext` is unset). Only the extensions a process can be started from count
/// ([`STARTABLE_EXTENSIONS`]): a `tool.js` earlier in PATH does not hide a later `tool.exe`. A
/// name with a folder is only completed with an extension. `None` when nothing is found (the
/// name is then used as given, and [`ServerProcess::spawn`] refuses a bare one). The current
/// folder is never searched: PATH entries that are not absolute (`.`, `bin`) are skipped, since
/// they would resolve against ish's folder and not the server's. PATH is split as Windows splits
/// it: a `;` inside double quotes belongs to the folder. A candidate counts when something that
/// is not a folder is there, also when it cannot be followed: the Store's `python.exe` aliases
/// are links that cannot be opened as files.
pub(crate) fn find_program(
    program: &str,
    path: Option<&str>,
    pathext: Option<&str>,
) -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};
    let extensions: Vec<String> = pathext
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(str::trim)
        .filter(|ext| {
            STARTABLE_EXTENSIONS
                .iter()
                .any(|startable| startable.eq_ignore_ascii_case(ext))
        })
        .map(str::to_string)
        .collect();
    let has_extension = Path::new(program)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|known| known[1..].eq_ignore_ascii_case(ext))
        });
    let candidates = |base: PathBuf| -> Option<PathBuf> {
        if has_extension {
            return is_program_file(&base).then_some(base);
        }
        extensions.iter().find_map(|ext| {
            let mut name = base.clone().into_os_string();
            name.push(ext);
            let candidate = PathBuf::from(name);
            is_program_file(&candidate).then_some(candidate)
        })
    };
    if program.contains(['/', '\\']) {
        return candidates(PathBuf::from(program));
    }
    if is_drive_relative(program) {
        // `C:tool` names the current folder of drive C:, which is not the server's folder.
        return None;
    }
    split_path_list(path?)
        .into_iter()
        .filter(|folder| Path::new(folder).is_absolute())
        .find_map(|folder| candidates(Path::new(&folder).join(program)))
}

/// Whether something that is not a folder is at `path`, followed when it is a link (a link that
/// cannot be followed, such as a Store app alias, counts).
fn is_program_file(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir())
        && !std::fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Whether `program` starts with a drive letter and a colon but no separator (`C:tool`).
fn is_drive_relative(program: &str) -> bool {
    let bytes = program.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !matches!(bytes.get(2), Some(b'/' | b'\\'))
}

/// A Windows PATH value split into folders as `std::env::split_paths` splits it on Windows: at
/// `;` outside double quotes, the quotes removed. Written out so it behaves the same when this
/// is built for another platform.
fn split_path_list(path: &str) -> Vec<String> {
    let mut folders = Vec::new();
    let mut folder = String::new();
    let mut quoted = false;
    for character in path.chars() {
        match character {
            '"' => quoted = !quoted,
            ';' if !quoted => folders.push(std::mem::take(&mut folder)),
            other => folder.push(other),
        }
    }
    folders.push(folder);
    folders
        .into_iter()
        .map(|folder| folder.trim().to_string())
        .filter(|folder| !folder.is_empty())
        .collect()
}

/// The extensions of files Windows can start a process from: programs, and batch files that the
/// standard library runs through `cmd.exe`.
const STARTABLE_EXTENSIONS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// Windows: refuses a program that [`server_command`] could not resolve to an absolute path, so
/// the standard library never searches for it itself (its search tries relative PATH entries,
/// against ish's folder, and ish's own folder). [`find_program`] has already looked in every
/// absolute folder of the server's PATH, as `cmd.exe` would, so this only turns "not found"
/// into a clear error.
#[cfg(windows)]
fn refuse_unresolved(program: &std::ffi::OsStr) -> std::io::Result<()> {
    if std::path::Path::new(program).is_absolute() {
        return Ok(());
    }
    let name = program.to_string_lossy();
    let message = if is_drive_relative(&name) {
        format!("'{name}' is relative to a drive's current folder; give the server's full path")
    } else {
        format!("'{name}' was not found on PATH (only its absolute folders are searched)")
    };
    Err(std::io::Error::new(std::io::ErrorKind::NotFound, message))
}

/// Most bytes of the server's stderr that are kept for error messages.
pub(crate) const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// How long `terminate` waits for the server to exit once its stdin is closed, before signalling it.
const STDIN_CLOSE_GRACE: Duration = Duration::from_millis(500);
/// How long `terminate` waits after the polite stop request before killing every process left.
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);
const EXIT_POLL: Duration = Duration::from_millis(10);
/// How often `terminate` looks for members of the server's group still running during the grace
/// period. Each look scans the process table, on a blocking thread.
#[cfg(unix)]
const GROUP_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct TailState {
    bytes: VecDeque<u8>,
    done: bool,
}

/// The last `STDERR_TAIL_BYTES` the server wrote to stderr.
#[derive(Clone, Default)]
pub(crate) struct StderrTail {
    state: Arc<Mutex<TailState>>,
    done: Arc<Notify>,
}

impl StderrTail {
    /// Reads `stderr` until it closes, keeping only its tail.
    pub(crate) fn drain(mut stderr: tokio::process::ChildStderr) -> Self {
        let tail = Self::default();
        let writer = tail.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 8 * 1024];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => writer.push(&buffer[..read]),
                }
            }
            writer.lock().done = true;
            writer.done.notify_waiters();
        });
        tail
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TailState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn push(&self, chunk: &[u8]) {
        let mut state = self.lock();
        let chunk = &chunk[chunk.len().saturating_sub(STDERR_TAIL_BYTES)..];
        let overflow = (state.bytes.len() + chunk.len()).saturating_sub(STDERR_TAIL_BYTES);
        state.bytes.drain(..overflow);
        state.bytes.extend(chunk);
    }

    /// The kept tail as text, trimmed; empty when the server wrote nothing.
    pub(crate) fn text(&self) -> String {
        let state = self.lock();
        let (front, back) = state.bytes.as_slices();
        let mut bytes = Vec::with_capacity(front.len() + back.len());
        bytes.extend_from_slice(front);
        bytes.extend_from_slice(back);
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// Waits until stderr has closed, at most `limit`, so a message composed after the server
    /// exits includes its last words.
    pub(crate) async fn settle(&self, limit: Duration) {
        let notified = self.done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.lock().done {
            return;
        }
        let _ = tokio::time::timeout(limit, notified).await;
    }

    /// `message`, followed by the server's stderr tail when it wrote any.
    pub(crate) fn annotate(&self, message: &str) -> String {
        let tail = self.text();
        if tail.is_empty() {
            message.to_string()
        } else {
            format!("{message}; server stderr (last {STDERR_TAIL_BYTES} bytes at most):\n{tail}")
        }
    }
}

/// A started MCP server and everything it starts. Ending it (`terminate`, or dropping it) ends all
/// of them.
pub(crate) struct ServerProcess {
    child: tokio::process::Child,
    /// The process group the server leads. Set until the leader is reaped: while the leader is an
    /// unreaped child of this process its group id cannot be reused, so signalling the group can
    /// only reach processes this client started.
    #[cfg(unix)]
    group: Option<i32>,
    #[cfg(windows)]
    job: Option<windows::Job>,
    ended: bool,
}

impl ServerProcess {
    /// Spawns `command` in a new process group (Unix) or Job Object (Windows). On Linux the
    /// server is also killed when this process dies, even by SIGKILL (see [`spawn_child`]).
    pub(crate) async fn spawn(mut command: tokio::process::Command) -> std::io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        #[cfg(windows)]
        refuse_unresolved(command.as_std().get_program())?;
        #[cfg(windows)]
        let job = windows::Job::new();
        let child = spawn_child(command).await?;
        #[cfg(windows)]
        let job = job.and_then(|job| {
            child
                .raw_handle()
                .and_then(|h| job.assign(h).then_some(job))
        });
        Ok(Self {
            #[cfg(unix)]
            group: child.id().and_then(|pid| i32::try_from(pid).ok()),
            #[cfg(windows)]
            job,
            child,
            ended: false,
        })
    }

    pub(crate) fn child_mut(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }

    /// Whether the server's own process has exited, without reaping it on Unix (reaping would
    /// free its process-group id for reuse).
    fn leader_exited(&mut self) -> bool {
        #[cfg(unix)]
        if let Some(pid) = self.group {
            // SAFETY: waitid with WNOWAIT only reports the state of our own child into a zeroed
            // siginfo_t; it does not reap it.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let rc = libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                );
                // A zero pid in the result means the child has not changed state yet.
                return rc != 0 || info_pid(&info) != 0;
            }
        }
        !matches!(self.child.try_wait(), Ok(None))
    }

    async fn wait_leader(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self.leader_exited() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(EXIT_POLL).await;
        }
    }

    /// Whether the server's group still has a running member besides its leader (whose pid is
    /// the group id). The process table is scanned on a blocking thread, not on the async worker
    /// that runs `terminate`. Where the process table cannot be read (Unix other than Linux and
    /// macOS) this is `false`, and the grace period ends with the leader.
    #[cfg(unix)]
    async fn group_has_others(group: i32) -> bool {
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            tests::note_group_scan(group);
            crate::jobs::procid::group_members(group as u32)
                .iter()
                .any(|member| member.pid != group as u32)
        })
        .await
        .unwrap_or(false)
    }

    /// Waits up to `limit` until the leader has exited and no other member of its group runs.
    #[cfg(unix)]
    async fn wait_group(&mut self, group: i32, limit: Duration) {
        self.wait_group_with(group, limit, Self::group_has_others)
            .await;
    }

    /// [`Self::wait_group`] with `scan` telling whether other members remain. Nothing outlasts
    /// `limit`: a scan still running at the deadline counts as "others remain" (the caller then
    /// kills the group), and no pause between scans runs past it.
    #[cfg(unix)]
    async fn wait_group_with<Scan, Scanning>(&mut self, group: i32, limit: Duration, scan: Scan)
    where
        Scan: Fn(i32) -> Scanning,
        Scanning: std::future::Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if self.leader_exited() {
                match tokio::time::timeout_at(deadline, scan(group)).await {
                    Ok(false) | Err(_) => return,
                    Ok(true) => {}
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            tokio::time::sleep_until((now + GROUP_POLL).min(deadline)).await;
        }
    }

    /// Ends the server and every process it started, as the MCP stdio lifecycle asks: the caller
    /// has closed its stdin; wait briefly for it to exit, then ask the whole group to stop
    /// (SIGTERM), give every member (the processes the server started too, also when the server
    /// itself already exited) the grace period, then kill whatever is left. Idempotent.
    pub(crate) async fn terminate(&mut self) {
        if self.ended {
            return;
        }
        self.wait_leader(STDIN_CLOSE_GRACE).await;
        #[cfg(unix)]
        if let Some(group) = self.group {
            // SAFETY: the group was created for this server and its leader is not reaped yet.
            unsafe { libc::killpg(group, libc::SIGTERM) };
            self.wait_group(group, TERM_GRACE).await;
            // SAFETY: as above; this ends members that ignored SIGTERM or outlived the grace.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            job.terminate();
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        #[cfg(unix)]
        {
            self.group = None;
        }
        self.ended = true;
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        // `group` is cleared once `terminate` has reaped the leader.
        #[cfg(unix)]
        if let Some(group) = self.group {
            // SAFETY: the group was created for this server and its leader is not reaped yet
            // (`kill_on_drop` and tokio reap it after this).
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        // Dropping the job handle (KILL_ON_JOB_CLOSE) ends its processes on Windows.
    }
}

/// Linux: the server gets SIGKILL when this process dies, so it does not outlive a host that was
/// killed without a chance to close it. `PR_SET_PDEATHSIG` fires when the *thread* that forked
/// the child exits, so the fork happens on one thread that lives as long as the process. A child
/// whose parent died between the fork and the `prctl` sees a different parent and does not start.
/// Only the server itself is covered; what it starts sees its stdin close and normally exits.
///
/// macOS and the BSDs have no such mechanism: a server outlives a host killed with SIGKILL there
/// unless it exits when its stdin closes, which MCP servers are expected to do.
#[cfg(target_os = "linux")]
async fn spawn_child(
    mut command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::sync::mpsc;
    use std::sync::OnceLock;

    type Job = Box<dyn FnOnce() + Send>;
    static SPAWNER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();

    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure runs in the forked child before exec and only makes async-signal-safe
    // calls (prctl, getppid).
    unsafe {
        command.as_std_mut().pre_exec(move || {
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::other("the parent process exited"));
            }
            Ok(())
        });
    }
    let sender = SPAWNER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("ish-mcp-spawner".into())
            .spawn(move || {
                for job in receiver {
                    job();
                }
            })
            .expect("start the MCP server spawner thread");
        Mutex::new(sender)
    });
    let runtime = tokio::runtime::Handle::current();
    let (reply, result) = tokio::sync::oneshot::channel();
    let job: Job = Box::new(move || {
        let _entered = runtime.enter();
        let _ = reply.send(command.spawn());
    });
    sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send(job)
        .map_err(|_| std::io::Error::other("the MCP server spawner thread is gone"))?;
    result
        .await
        .map_err(|_| std::io::Error::other("the MCP server spawner thread is gone"))?
}

#[cfg(not(target_os = "linux"))]
async fn spawn_child(
    mut command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    command.spawn()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn info_pid(info: &libc::siginfo_t) -> libc::pid_t {
    // SAFETY: the caller passes a siginfo_t filled by waitid.
    unsafe { info.si_pid() }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
unsafe fn info_pid(info: &libc::siginfo_t) -> libc::pid_t {
    info.si_pid
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// A Job Object that kills every process in it when its last handle closes, so the server and
    /// what it started end even if this process exits without closing the client.
    pub(super) struct Job(Handle);

    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub(super) fn new() -> Option<Self> {
            // SAFETY: creates an anonymous job; the limit struct is fully initialized.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let job = Self(handle);
                let mut info = ExtendedLimitInformation::default();
                info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&mut info as *mut ExtendedLimitInformation).cast(),
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                );
                (ok != 0).then_some(job)
            }
        }

        /// Puts the freshly started server in the job; processes it starts afterwards join it too.
        /// A process the server starts in the moment between its creation and this call is not
        /// tracked: the standard library cannot start a process suspended.
        pub(super) fn assign(&self, process: std::os::windows::io::RawHandle) -> bool {
            // SAFETY: both handles are valid for the duration of the call.
            unsafe { AssignProcessToJobObject(self.0, process as Handle) != 0 }
        }

        pub(super) fn terminate(self) {
            // SAFETY: the handle is owned by this value.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{find_program, server_command_in};

    /// The process groups scanned during a grace period, with the thread each scan ran on.
    #[cfg(unix)]
    static GROUP_SCANS: std::sync::Mutex<Vec<(i32, std::thread::ThreadId)>> =
        std::sync::Mutex::new(Vec::new());

    #[cfg(unix)]
    pub(super) fn note_group_scan(group: i32) {
        GROUP_SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((group, std::thread::current().id()));
    }

    /// The grace period's process-table scans run on a blocking thread, never on the async
    /// worker that ends the server (here the test's own thread: a current-thread runtime).
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_group_scan_runs_off_the_async_worker() {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "exit 0"]);
        let mut server = super::ServerProcess::spawn(command).await.unwrap();
        let group = server.group.expect("the server leads a process group");
        server.terminate().await;
        let scans: Vec<std::thread::ThreadId> = GROUP_SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(scanned, _)| *scanned == group)
            .map(|(_, thread)| *thread)
            .collect();
        assert!(!scans.is_empty(), "the server's group was never scanned");
        let worker = std::thread::current().id();
        assert!(
            scans.iter().all(|thread| *thread != worker),
            "a scan ran on the async worker"
        );
    }

    /// PATH entries that are not absolute are skipped, so a folder named relatively (`.`,
    /// `bin`) is never searched, even when it holds the program; the absolute entries after it
    /// still are.
    #[test]
    fn relative_path_entries_are_not_searched() {
        let relative = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let absolute = tempfile::tempdir().unwrap();
        std::fs::write(relative.path().join("tool.cmd"), "@echo off").unwrap();
        let name = relative.path().file_name().unwrap().to_string_lossy();
        assert_eq!(find_program("tool", Some(&name), Some(".cmd")), None);
        assert_eq!(
            find_program("tool", Some(&format!(".;{name}")), Some(".cmd")),
            None
        );
        std::fs::write(absolute.path().join("tool.cmd"), "@echo off").unwrap();
        let path = format!("{name};{}", absolute.path().display());
        assert_eq!(
            find_program("tool", Some(&path), Some(".cmd")),
            Some(absolute.path().join("tool.cmd"))
        );
    }

    /// A `;` inside a quoted PATH entry belongs to the folder, as Windows splits PATH.
    #[test]
    fn quoted_path_entries_keep_their_semicolons() {
        assert_eq!(
            super::split_path_list(r#""C:\a;b";C:\c; ;"#),
            vec![r"C:\a;b".to_string(), r"C:\c".to_string()]
        );
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("a;b");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("tool.cmd"), "@echo off").unwrap();
        let path = format!("\"{}\";{}", folder.display(), root.path().display());
        assert_eq!(
            find_program("tool", Some(&path), Some(".cmd")),
            Some(folder.join("tool.cmd"))
        );
    }

    /// A link that cannot be followed counts as a program (the Store's app aliases are such
    /// links); a folder does not.
    #[cfg(unix)]
    #[test]
    fn a_link_that_cannot_be_followed_counts_and_a_folder_does_not() {
        let folder = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            folder.path().join("missing"),
            folder.path().join("tool.exe"),
        )
        .unwrap();
        std::fs::create_dir(folder.path().join("dir.exe")).unwrap();
        let path = folder.path().display().to_string();
        assert_eq!(
            find_program("tool", Some(&path), Some(".exe")),
            Some(folder.path().join("tool.exe"))
        );
        assert_eq!(find_program("dir", Some(&path), Some(".exe")), None);
    }

    /// `C:tool` (the current folder of a drive) is never looked up in PATH. Unix only: there a
    /// file can carry that name, and before this rule it was found.
    #[cfg(unix)]
    #[test]
    fn a_drive_relative_name_is_not_looked_up() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("C:tool.cmd"), "").unwrap();
        let path = folder.path().display().to_string();
        assert_eq!(find_program("C:tool", Some(&path), Some(".cmd")), None);
    }

    /// A relative program with a folder is taken relative to the spec's `cwd` (ish's folder when
    /// there is none) on every platform, and started by its absolute path.
    #[test]
    fn a_relative_program_with_a_folder_is_taken_from_the_cwd() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub").join("server"), "").unwrap();
        std::fs::write(root.path().join("sub").join("server.cmd"), "@echo off").unwrap();
        // PATHEXT in lower case, as the file is named (a case-insensitive file system reports a
        // candidate under the PATHEXT spelling).
        let host = [
            ("PATH".to_string(), String::new()),
            ("PATHEXT".to_string(), ".cmd".to_string()),
        ]
        .into_iter()
        .collect();
        let program = |cwd: Option<String>| {
            std::path::PathBuf::from(
                server_command_in(&host, &["sub/server".to_string()], cwd, None)
                    .as_std()
                    .get_program(),
            )
        };
        let expected = if cfg!(windows) {
            root.path().join("sub").join("server.cmd")
        } else {
            root.path().join("sub").join("server")
        };
        assert_eq!(program(Some(root.path().display().to_string())), expected);
        assert_eq!(
            program(None),
            std::env::current_dir().unwrap().join("sub/server")
        );
    }

    /// A bare name not found in an absolute PATH folder is refused when the server starts, also
    /// when a relative PATH entry holds it; a drive-relative name is refused with its own reason.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_program_not_found_on_path_is_refused() {
        let relative = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let system =
            std::path::PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        std::fs::copy(
            system.join("whoami.exe"),
            relative.path().join("ishprobe.exe"),
        )
        .unwrap();
        let name = relative.path().file_name().unwrap().to_string_lossy();
        let host = [("PATH".to_string(), format!("{name};{}", system.display()))]
            .into_iter()
            .collect();
        for (program, reason) in [
            ("ishprobe", "was not found on PATH"),
            ("C:whoami", "relative to a drive's current folder"),
        ] {
            let command = server_command_in(&host, &[program.to_string()], None, None);
            let error = match super::ServerProcess::spawn(command).await {
                Ok(_) => panic!("{program} was started"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    /// The process environment is read as text without failing on a variable that is not
    /// Unicode (`std::env::vars` panics on one): run in a child of this test with such a
    /// variable set.
    #[cfg(unix)]
    #[test]
    fn a_variable_that_is_not_unicode_does_not_stop_a_server_start() {
        const CHILD: &str = "ISH_TEST_NOT_UNICODE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let command = super::server_command(&["server".to_string()], None, None);
            assert!(command
                .as_std()
                .get_envs()
                .all(|(name, _)| name != "ISH_TEST_LATIN1"));
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::process::tests::a_variable_that_is_not_unicode_does_not_stop_a_server_start",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("ISH_TEST_LATIN1", std::ffi::OsStr::from_bytes(b"caf\xe9"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "the child failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout)
        );
        // The child ran this test, not nothing.
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    /// A scan still running at the deadline ends the wait (as "others remain").
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_group_scan_is_bounded_by_the_deadline() {
        let mut server = exited_server().await;
        let group = server.group.unwrap();
        let started = std::time::Instant::now();
        server
            .wait_group_with(group, std::time::Duration::from_millis(100), |_| async {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                false
            })
            .await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "waited {:?}",
            started.elapsed()
        );
        server.terminate().await;
    }

    /// The pause between scans does not run past the deadline.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn the_pause_between_scans_ends_at_the_deadline() {
        let mut server = exited_server().await;
        let group = server.group.unwrap();
        let started = std::time::Instant::now();
        server
            .wait_group_with(group, std::time::Duration::from_millis(1), |_| async {
                true
            })
            .await;
        assert!(
            started.elapsed() < super::GROUP_POLL * 3 / 4,
            "waited {:?}",
            started.elapsed()
        );
        server.terminate().await;
    }

    /// A server whose own process has exited (its group not yet reaped).
    #[cfg(unix)]
    async fn exited_server() -> super::ServerProcess {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "exit 0"]);
        let mut server = super::ServerProcess::spawn(command).await.unwrap();
        assert!(server.wait_leader(std::time::Duration::from_secs(10)).await);
        server
    }

    /// Only `.com`, `.exe`, `.bat` and `.cmd` count, whatever PATHEXT lists: a script earlier in
    /// PATH does not hide a program later in it.
    #[test]
    fn only_startable_pathext_extensions_match() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(first.path().join("tool.js"), "").unwrap();
        std::fs::write(first.path().join("tool.vbs"), "").unwrap();
        std::fs::write(second.path().join("tool.exe"), "").unwrap();
        let path = format!("{};{}", first.path().display(), second.path().display());
        // Lower case, as the files are named (a case-insensitive file system reports a candidate
        // under the PATHEXT spelling).
        let pathext = Some(".js;.vbs;.com;.exe;.bat;.cmd");
        assert_eq!(
            find_program("tool", Some(&path), pathext),
            Some(second.path().join("tool.exe"))
        );
        assert_eq!(find_program("tool.js", Some(&path), pathext), None);
    }

    /// A stdio MCP server inherits the allowlist without ish's provider credentials (by name and
    /// by value), and the spec's own variables, which win.
    #[test]
    fn a_server_gets_no_provider_credential_and_the_spec_variables_win() {
        let host = [
            ("PATH", "/bin"),
            ("HOME", "/home/u"),
            ("OPENAI_API_KEY", "sk-fake-one-0123456789"),
            ("ANTHROPIC_API_KEY", "sk-fake-two-0123456789"),
            ("SSL_CERT_FILE", "sk-fake-one-0123456789"),
            ("RANDOM_THING", "y"),
            ("LANG", "C"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let spec = std::collections::HashMap::from([
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ("SERVER_TOKEN".to_string(), "chosen-by-the-user".to_string()),
        ]);
        let command = server_command_in(&host, &["server".to_string()], None, Some(spec));
        let env: std::collections::BTreeMap<String, String> = command
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        assert_eq!(
            env,
            [
                ("HOME", "/home/u"),
                ("LANG", "en_US.UTF-8"),
                ("PATH", "/bin"),
                ("SERVER_TOKEN", "chosen-by-the-user"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
        );
    }

    #[test]
    fn a_bare_name_is_found_with_the_pathext_extensions_in_path_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::write(second.path().join("npx.cmd"), "@echo off").unwrap();
        std::fs::write(second.path().join("npx"), "#!/bin/sh").unwrap();
        std::fs::write(first.path().join("uvx.exe"), "").unwrap();
        let path = format!(
            "{};\"{}\";",
            first.path().display(),
            second.path().display()
        );
        // Lower case, as the files are named: a case-insensitive file system would report a
        // `.CMD` candidate under that spelling.
        let pathext = Some(".com;.exe;.bat;.cmd");
        assert_eq!(
            find_program("npx", Some(&path), pathext),
            Some(second.path().join("npx.cmd"))
        );
        assert_eq!(
            find_program("uvx", Some(&path), pathext),
            Some(first.path().join("uvx.exe"))
        );
        // A name with a known extension (compared without case) is taken as is.
        assert_eq!(
            find_program("npx.cmd", Some(&path), Some(".COM;.EXE;.BAT;.CMD")),
            Some(second.path().join("npx.cmd"))
        );
        assert_eq!(find_program("missing", Some(&path), pathext), None);
        assert_eq!(find_program("npx", None, pathext), None);
        // The default extensions when PATHEXT is unset, and a name with a folder.
        std::fs::write(second.path().join("tool.CMD"), "@echo off").unwrap();
        let tool = second.path().join("tool");
        assert_eq!(
            find_program(&tool.to_string_lossy(), None, None),
            Some(second.path().join("tool.CMD"))
        );
    }
}

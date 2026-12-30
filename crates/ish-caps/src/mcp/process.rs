//! The operating-system process behind a stdio MCP server.
//!
//! The server is started in a container this client owns, so that ending it also ends whatever it
//! started (a server launched through `npx` or `uvx` runs as a grandchild of the client): its own
//! process group on Unix, a Job Object that kills its processes when closed on Windows. Its stderr
//! is read continuously into a small ring, so a server that logs never blocks on a full pipe and an
//! error can still quote the end of what it printed.

#[cfg(windows)]
use crate::jobs::job_object::Job;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

/// What a stdio MCP server is started with.
#[derive(Clone, Default)]
pub struct StdioServer {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// The name the program is told it was started by, where that is not `command[0]`: a program
    /// started at the target of a link still finds what belongs to the link (`.venv/bin/python`
    /// its virtual environment).
    pub argv0: Option<String>,
    pub cwd: Option<String>,
    pub env: Option<std::collections::HashMap<String, String>>,
}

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
/// folder when there is none) on every platform, and started by its absolute path. Where a sandbox holds commands to
/// their places, a plain name is not looked up in one of those ([`crate::own_program`]): an error when PATH finds the
/// program nowhere else.
pub(crate) fn server_command(server: &StdioServer) -> Result<tokio::process::Command, String> {
    let StdioServer {
        command, cwd, env, ..
    } = server;
    let host = crate::shell::process_environment();
    #[allow(unused_mut)]
    let mut started = server_command_in(&host, command, cwd.clone(), env.clone())?;
    // Windows finds a program's folder by its own path, and has no link in its place to lose.
    #[cfg(unix)]
    if let Some(argv0) = &server.argv0 {
        started.arg0(argv0);
    }
    Ok(started)
}

/// [`server_command`] with `host` as the process environment.
fn server_command_in(
    host: &std::collections::BTreeMap<String, String>,
    command: &[String],
    cwd: Option<String>,
    env: Option<std::collections::HashMap<String, String>>,
) -> Result<tokio::process::Command, String> {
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
    let path = std::ffi::OsStr::new(lookup("PATH").unwrap_or_default());
    let kept = crate::own_program::server_program_on(&command[0], path)
        .transpose()
        // There the lookup below says it, and leaves out relative entries itself.
        .or_else(|why| match why {
            crate::own_program::NoProgram::Missing(_) if cfg!(windows) => Ok(None),
            why => Err(why),
        })
        .map_err(|why| why.of_a_server())?;
    #[cfg(unix)]
    let by_name = kept.is_some();
    let program = if let Some(kept) = kept {
        kept
    } else if cfg!(windows) {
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
    #[cfg(unix)]
    if by_name {
        cmd.arg0(&command[0]);
    }
    cmd.args(&command[1..]);
    cmd.env_clear();
    cmd.envs(vars);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    Ok(cmd)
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
const STDIN_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// How long `terminate` waits after the polite stop request before killing every process left.
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(1);
const EXIT_POLL: Duration = Duration::from_millis(10);
/// How often `terminate` looks for members of the server's group still running during the grace
/// period. Each look scans the process table, on a blocking thread.
#[cfg(unix)]
const GROUP_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct TailState {
    bytes: VecDeque<u8>,
    done: bool,
    /// More was written than is kept.
    cut: bool,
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
        state.cut |= state.bytes.len() + chunk.len() > STDERR_TAIL_BYTES;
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

    /// `message`, followed by the server's stderr tail when it wrote any, as `shown` renders it
    /// (it is told whether more was written than the tail holds).
    pub(crate) fn annotate(
        &self,
        message: &str,
        shown: impl FnOnce(String, bool) -> String,
    ) -> String {
        let cut = self.lock().cut;
        let tail = shown(self.text(), cut);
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
    /// Ends the group when this process dies.
    #[cfg(unix)]
    watcher: Option<tokio::process::Child>,
    /// Shared with the thread that holds shells before it is ended: the last one to drop it closes it.
    #[cfg(windows)]
    job: Option<std::sync::Arc<Job>>,
    /// The server's program: ending it while it starts holds a shell of its installation
    /// ([`crate::jobs::runtime_hold`]), as for every program that runs in its job.
    #[cfg(windows)]
    program: std::path::PathBuf,
    ended: bool,
}

#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x4;

/// Puts the suspended `child` in `job` and lets it run.
#[cfg(windows)]
fn contain(child: &tokio::process::Child, job: &Job) -> std::io::Result<()> {
    let (Some(handle), Some(pid)) = (child.raw_handle(), child.id()) else {
        return Err(std::io::Error::other("it has already ended"));
    };
    #[cfg(test)]
    if let Some(hook) = BEFORE_ASSIGNMENT.with(std::cell::Cell::get) {
        hook()?;
    }
    if !job.assign(handle) {
        return Err(std::io::Error::last_os_error());
    }
    resume(pid)
}

/// What a test puts between the start of a server and its assignment; an error is a failed one.
#[cfg(all(test, windows))]
type Hook = fn() -> std::io::Result<()>;
#[cfg(all(test, windows))]
thread_local! {
    static BEFORE_ASSIGNMENT: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
}

/// Resumes the threads of a process started suspended.
#[cfg(windows)]
fn resume(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    /// `THREADENTRY32`.
    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread: u32,
        owner: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }

    const SNAP_THREADS: u32 = 0x4;
    const SUSPEND_RESUME: u32 = 0x2;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
        fn Thread32First(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: RawHandle, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread: u32) -> RawHandle;
        fn ResumeThread(thread: RawHandle) -> u32;
    }

    // SAFETY: the handles are owned from where they are made; `entry` says its own size.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(SNAP_THREADS, 0);
        if snapshot as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            ..ThreadEntry::default()
        };
        let mut resumed = false;
        let mut more = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.owner == pid {
                let thread = OpenThread(SUSPEND_RESUME, 0, entry.thread);
                if thread.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(std::io::Error::last_os_error());
                }
                resumed = true;
            }
            more = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        if resumed {
            Ok(())
        } else {
            Err(std::io::Error::other("its thread was not found"))
        }
    }
}

/// Whether the system can end a child when its parent dies (Linux's `PR_SET_PDEATHSIG`). It ends the child alone: what
/// a launcher (`npx`, `uvx`) started is ended by the watcher process, as elsewhere on Unix ([`watch_for_host_death`]).
#[cfg(unix)]
const HAS_DEATH_SIGNAL: bool = cfg!(target_os = "linux");

impl ServerProcess {
    /// Spawns `command` in a new process group (Unix) or Job Object (Windows). The server also
    /// ends when this process dies, however it does (Ctrl-C, SIGKILL): by a watcher process on Unix
    /// ([`watch_for_host_death`]), on Linux also by the death signal ([`spawn_child`]), by the job on
    /// Windows.
    pub(crate) async fn spawn(command: tokio::process::Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        return Self::spawn_with(command, HAS_DEATH_SIGNAL).await;
        #[cfg(windows)]
        Self::spawn_with(command, false).await
    }

    async fn spawn_with(
        mut command: tokio::process::Command,
        death_signal: bool,
    ) -> std::io::Result<Self> {
        // On Windows the Job Object ends the server, in `drop` too: ended by the standard drop of its
        // child, a starting shell would not be held first.
        command.kill_on_drop(!cfg!(windows));
        #[cfg(windows)]
        let program = std::path::PathBuf::from(command.as_std().get_program());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        #[cfg(windows)]
        refuse_unresolved(command.as_std().get_program())?;
        // The job is there first and the server starts suspended: nothing of it runs, or starts
        // anything, before it is in the job.
        #[cfg(windows)]
        let job = {
            let job = Job::new().ok_or_else(std::io::Error::last_os_error)?;
            command.creation_flags(CREATE_SUSPENDED);
            job
        };
        #[cfg(target_os = "linux")]
        let child = if death_signal {
            spawn_child(command).await?
        } else {
            command.spawn()?
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let child = command.spawn()?;
        #[cfg(windows)]
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let group = child.id().and_then(|pid| i32::try_from(pid).ok());
        // A watcher that cannot be started leaves the server to end when its stdin closes.
        #[cfg(unix)]
        let watcher = group.and_then(|group| watch_for_host_death(group).ok());
        #[cfg(not(target_os = "linux"))]
        let _ = death_signal;
        #[cfg(windows)]
        let job = match contain(&child, &job) {
            Ok(()) => Some(std::sync::Arc::new(job)),
            Err(error) => {
                // Still suspended: it has run nothing.
                let _ = child.start_kill();
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("the server could not be put in a job object: {error}"),
                ));
            }
        };
        Ok(Self {
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            watcher,
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            program,
            child,
            ended: false,
        })
    }

    pub(crate) fn child_mut(&mut self) -> &mut tokio::process::Child {
        &mut self.child
    }

    /// Sends `signal` to the server's process group while the group id is still the server's
    /// ([`ServerProcess::group_held`]). A group id that nothing of the server holds any more may
    /// already name another program's group, which must not be signalled.
    #[cfg(unix)]
    fn signal_group(&self, group: i32, signal: i32) {
        if !Self::group_held(group) {
            return;
        }
        #[cfg(test)]
        tests::note_group_signal(group, signal);
        // SAFETY: the group was created for this server and something still holds its id.
        unsafe { libc::killpg(group, signal) };
    }

    /// Whether the id of the server's group still belongs to it.
    ///
    /// 1. Its leader (whose pid is the group id) is our child and not reaped, running or not.
    ///    The system gives a pid out again only once the process was reaped and no process group
    ///    has the pid as its id, so until then the id is the server's. This is every case in a
    ///    host that does not ignore `SIGCHLD`: the leader is reaped by `terminate`, after the
    ///    last signal.
    /// 2. The leader is gone (a host that ignores `SIGCHLD` has its children reaped by the system
    ///    as they exit): the group is the server's while members of it run and none of them has
    ///    the leader's pid. A process with that pid is not ours, and a pid is given out again
    ///    only after the server's group ended: the group it leads is another program's.
    ///
    /// What the second rule cannot tell from the server's own orphans, in a host that ignores
    /// `SIGCHLD` only: the server and all it started have exited, the system has since given the
    /// same pid (after going through every other one) to a process that made a group of its own
    /// and has exited in turn, while members of that group still run. No Unix call names a
    /// group by anything but its number, so that group would be signalled.
    #[cfg(unix)]
    fn group_held(group: i32) -> bool {
        // SAFETY: waitid with WNOWAIT only reports the state of our own child into a zeroed
        // siginfo_t; it does not reap it. It fails (ECHILD) once the child was reaped.
        let leader_unreaped = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                group as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
        };
        if leader_unreaped {
            return true;
        }
        let members = crate::jobs::procid::group_members(group as u32);
        !members.is_empty() && members.iter().all(|member| member.pid != group as u32)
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

    /// Whether the process itself exits within `limit`. It is not reaped: its group can still be ended.
    pub(crate) async fn wait_leader(&mut self, limit: Duration) -> bool {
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
        let _exited = self.wait_leader(STDIN_CLOSE_GRACE).await;
        #[cfg(unix)]
        if let Some(group) = self.group {
            self.signal_group(group, libc::SIGTERM);
            self.wait_group(group, TERM_GRACE).await;
            // This ends members that ignored SIGTERM or outlived the grace.
            self.signal_group(group, libc::SIGKILL);
        }
        // Before the server is reaped, so the watcher never signals an id that was given out again.
        #[cfg(unix)]
        if let Some(mut watcher) = self.watcher.take() {
            let _ = watcher.kill().await;
        }
        // Held until everything has ended, also what outlived the server. The job stays with `self` meanwhile, so
        // a `terminate` that is dropped here still ends the server.
        #[cfg(windows)]
        let _held = {
            let job = self.job.clone();
            let program = (!_exited).then(|| self.program.clone());
            if program.is_none() && job.as_ref().is_none_or(|job| job.is_empty()) {
                None
            } else {
                tokio::task::spawn_blocking(move || hold_shells(job.as_deref(), program))
                    .await
                    .ok()
            }
        };
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            crate::jobs::runtime_hold::ending();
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
            // `kill_on_drop` and tokio reap the leader after this, unless the system already did.
            self.signal_group(group, libc::SIGKILL);
            if let Some(watcher) = self.watcher.as_mut() {
                let _ = watcher.start_kill();
            }
        }
        // Dropping the job handle (KILL_ON_JOB_CLOSE) ends its processes on Windows: here when none is left, else
        // on a thread that first holds the shells they need, as one may still be starting. When ish exits before
        // it is done, the handle closes all the same.
        #[cfg(windows)]
        match self.job.take() {
            Some(job) if !job.is_empty() => {
                let program = (!self.leader_exited()).then(|| std::mem::take(&mut self.program));
                let kept = job.clone();
                let thread = std::thread::Builder::new()
                    .name("ish-mcp-end".into())
                    .spawn(move || {
                        let _held = hold_shells(Some(&job), program);
                        crate::jobs::runtime_hold::ending();
                        // Not left to the close of the handle: a `terminate` that was dropped may still share it.
                        job.terminate();
                    });
                // No thread can be made: the job is ended at once, with no shell held. Said outright for the same
                // reason.
                if thread.is_err() {
                    kept.terminate();
                }
            }
            Some(_) => {}
            // It could not be put in a job (Windows refuses that only for a process that has already exited, or
            // when no job can be made): its leader is ended at once, without a held shell; `terminate` holds one
            // for it too.
            None if !self.ended => {
                let _ = self.child.start_kill();
            }
            None => {}
        }
    }
}

/// Windows: holds a shell for each installation of an MSYS2 or Cygwin runtime that is in use by the server's
/// `program` (given while it runs) or by a process of its `job`: the program may be a launcher (`npx.cmd`,
/// `cmd /c bash …`) with the shell below it. Blocks: not for an async worker.
#[cfg(windows)]
fn hold_shells(
    job: Option<&Job>,
    program: Option<std::path::PathBuf>,
) -> crate::jobs::runtime_hold::Held {
    crate::jobs::runtime_hold::hold_all(|| {
        let mut programs = job.map(Job::images).unwrap_or_default();
        programs.extend(program.clone());
        programs
    })
}

/// Linux: the server gets SIGKILL when this process dies, so it does not outlive a host that was
/// killed without a chance to close it. `PR_SET_PDEATHSIG` fires when the *thread* that forked
/// the child exits, so the fork happens on one thread that lives as long as the process. A child
/// whose parent died between the fork and the `prctl` sees a different parent and does not start.
/// Only the server itself is covered: [`watch_for_host_death`] ends what it starts.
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

/// Starts the process that kills the server's process group `group` once this process is gone. A server leads a
/// group of its own, so a Ctrl-C at the terminal ends the host and never reaches the server; one that does not
/// exit when its stdin closes would run on. The watcher waits for the end of a pipe whose other end only this
/// process holds, so it acts however this process ends. It is in a group of its own and ignores the terminal's
/// signals. Ending the server ends it first.
#[cfg(unix)]
fn watch_for_host_death(group: i32) -> std::io::Result<tokio::process::Child> {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args([
            "-c",
            "trap '' HUP INT TERM; while read -r _; do :; done; kill -s KILL -- \"-$1\"",
            "ish-mcp-watcher",
            &group.to_string(),
        ])
        .env_clear()
        .current_dir("/")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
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

#[cfg(test)]
mod tests {
    use super::{find_program, server_command_in};

    /// A server started at the target of a link is told the link's name.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_is_told_the_name_it_was_given() {
        let shell = |argv0: Option<&str>| super::StdioServer {
            command: ["/bin/sh", "-c", "echo $0"].map(String::from).to_vec(),
            argv0: argv0.map(String::from),
            ..Default::default()
        };
        for (argv0, told) in [
            (Some("/work/bin/link"), "/work/bin/link"),
            (None, "/bin/sh"),
        ] {
            let output = super::server_command(&shell(argv0))
                .unwrap()
                .output()
                .await
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), told);
        }
    }

    /// The process groups scanned during a grace period, with the thread each scan ran on.
    #[cfg(unix)]
    static GROUP_SCANS: std::sync::Mutex<Vec<(i32, std::thread::ThreadId)>> =
        std::sync::Mutex::new(Vec::new());

    /// The signals sent to process groups, with the group.
    #[cfg(unix)]
    static GROUP_SIGNALS: std::sync::Mutex<Vec<(i32, i32)>> = std::sync::Mutex::new(Vec::new());

    #[cfg(unix)]
    pub(super) fn note_group_signal(group: i32, signal: i32) {
        GROUP_SIGNALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((group, signal));
    }

    /// An application's server by a plain name: not the program a confined command put on `PATH`.
    #[cfg(unix)]
    #[test]
    fn a_servers_name_is_not_looked_up_where_confined_commands_write() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
        let program = |folder: &str| {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            let file = root.join(folder).join("npx-stand-in");
            std::fs::write(&file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            file.display().to_string()
        };
        let (planted, own) = (program("work/.venv/bin"), program("system"));
        let sandbox =
            crate::os_sandbox::LocalSandbox::new(&root.join("work").display().to_string());
        let command = |name: &str, folders: &[&str]| {
            let entries = folders.iter().map(|folder| root.join(folder));
            let path = std::env::join_paths(std::iter::once(".".into()).chain(entries)).unwrap();
            let host = [("PATH".to_string(), path.into_string().unwrap())].into();
            let command = super::server_command_in(&host, &[name.to_string()], None, None)?;
            Ok::<_, String>(
                command
                    .as_std()
                    .get_program()
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let both = ["work/.venv/bin", "system"];
        // Without a sandbox that holds its commands the folder is one like any other.
        let found = command("npx-stand-in", &both).unwrap();
        assert!(["npx-stand-in", &planted].contains(&&*found), "{found}");
        let _sandbox = sandbox.with_confinement(crate::confine::ConfinementSettings::default());
        assert_eq!(command("npx-stand-in", &both), Ok(own));
        let why = command("npx-stand-in", &both[..1]).unwrap_err();
        for part in ["'npx-stand-in'", &planted, "by its absolute path"] {
            assert!(why.contains(part), "{why}");
        }
        assert_eq!(command(&planted, &both), Ok(planted.clone()));
    }

    /// A server that ignores the end of its input, and what it started (as a launcher does), end with a host that
    /// Ctrl-C ended: where there is no death signal, and as servers are started on this system. The test runs itself
    /// again as that host. Closing the server ends the watcher.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_and_what_it_started_end_with_an_interrupted_host() {
        use std::time::{Duration, Instant};
        const HOST: &str = "ISH_TEST_MCP_WATCHER_HOST";
        let server_command = |pids: &std::path::Path| {
            let mut command = tokio::process::Command::new("sh");
            command
                .args([
                    "-c",
                    "sleep 63 & echo \"$$ $!\" > \"$1.new\"; mv \"$1.new\" \"$1\"; while :; do sleep 1; done",
                    "server",
                ])
                .arg(pids)
                .stdin(std::process::Stdio::piped());
            command
        };
        let started = |pids: &std::path::Path| -> Vec<(u32, u64)> {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Ok(text) = std::fs::read_to_string(pids) {
                    let pids = text.split_whitespace().map(|pid| pid.parse().unwrap());
                    return pids
                        .map(|pid| (pid, crate::jobs::procid::start_time(pid).unwrap()))
                        .collect();
                }
                assert!(Instant::now() < deadline, "the server did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        if let Some(pids) = std::env::var_os(HOST) {
            let _server = super::ServerProcess::spawn_with(server_command(pids.as_ref()), false)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            return;
        }
        let folder = tempfile::tempdir().unwrap();

        let pids = folder.path().join("closed");
        let mut server = super::ServerProcess::spawn_with(server_command(&pids), false)
            .await
            .unwrap();
        let watcher = server.watcher.as_ref().and_then(|child| child.id());
        let watcher = watcher.expect("a watcher runs");
        let watcher = (watcher, crate::jobs::procid::start_time(watcher).unwrap());
        started(&pids);
        server.terminate().await;
        assert!(!crate::jobs::procid::may_be_alive(watcher.0, watcher.1));

        let pids = folder.path().join("interrupted");
        let mut host = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::process::tests::a_server_and_what_it_started_end_with_an_interrupted_host",
            ])
            .env(HOST, &pids)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let processes = started(&pids);
        // SAFETY: the host is this test's own unreaped child.
        unsafe { libc::kill(host.id() as i32, libc::SIGINT) };
        host.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let left = loop {
            let mut left = processes.clone();
            left.retain(|(pid, start)| crate::jobs::procid::may_be_alive(*pid, *start));
            if left.is_empty() || Instant::now() >= deadline {
                break left;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        for (pid, start) in &left {
            crate::jobs::procid::signal_if_same(*pid, *start, libc::SIGKILL);
        }
        assert!(left.is_empty(), "outlived the interrupted host: {left:?}");
    }

    /// A server whose leader the system reaped (a host that ignores `SIGCHLD`) and whose group
    /// has no member left is not signalled: its group id may name another program's group by
    /// then. Here the test reaps the leader itself, as the system would.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_group_nothing_holds_any_more_is_not_signalled() {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "exit 0"]);
        let server = super::ServerProcess::spawn(command).await.unwrap();
        let group = server.group.expect("the server leads a process group");
        let mut status = 0;
        // SAFETY: reaps our own child, as a SIGCHLD set to SIG_IGN would.
        assert_eq!(unsafe { libc::waitpid(group, &mut status, 0) }, group);
        drop(server);
        let signals: Vec<i32> = GROUP_SIGNALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(signalled, _)| *signalled == group)
            .map(|(_, signal)| *signal)
            .collect();
        assert_eq!(signals, Vec::<i32>::new());
    }

    /// The signals sent to `group` so far.
    #[cfg(unix)]
    fn signals_to(group: i32) -> Vec<i32> {
        GROUP_SIGNALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(signalled, _)| *signalled == group)
            .map(|(_, signal)| *signal)
            .collect()
    }

    /// Waits until no member of `group` runs.
    #[cfg(unix)]
    async fn group_gone(group: i32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !crate::jobs::procid::group_members(group as u32).is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "group {group} still runs"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A reaped leader's group id that now is the pid of a process that is not ours: that
    /// process leads another program's group, which is not signalled. The other program here is
    /// a grandchild of the test that made a group of its own, so it is nobody's child any more.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn a_group_led_by_a_process_that_is_not_the_server_is_not_signalled() {
        let mut ends = [0i32; 2];
        // SAFETY: plain system calls; between `fork` and `_exit` the children call only
        // async-signal-safe functions.
        let other = unsafe {
            assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
            let child = libc::fork();
            assert!(child >= 0);
            if child == 0 {
                if libc::fork() == 0 {
                    libc::setpgid(0, 0);
                    let pid = libc::getpid();
                    libc::write(ends[1], (&pid as *const i32).cast(), 4);
                    libc::sleep(120);
                }
                libc::_exit(0);
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
            let mut pid = 0i32;
            assert_eq!(libc::read(ends[0], (&mut pid as *mut i32).cast(), 4), 4);
            libc::close(ends[0]);
            libc::close(ends[1]);
            pid
        };
        let members = crate::jobs::procid::group_members(other as u32);
        assert_eq!(
            members.iter().map(|m| m.pid).collect::<Vec<_>>(),
            [other as u32]
        );
        let held = super::ServerProcess::group_held(other);
        // SAFETY: ends the process this test made.
        unsafe { libc::kill(other, libc::SIGKILL) };
        group_gone(other).await;
        assert!(!held, "another program's group counted as the server's");
    }

    /// What a server left running when it exited is still ended when its leader was reaped by
    /// the system (a host that ignores `SIGCHLD`; here the test reaps it): the group has members
    /// and none of them has the leader's pid.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn what_a_reaped_server_left_running_is_still_signalled() {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 120 & exit 0"]);
        command.stdin(std::process::Stdio::null());
        command.stdout(std::process::Stdio::null());
        let server = super::ServerProcess::spawn(command).await.unwrap();
        let group = server.group.expect("the server leads a process group");
        let mut status = 0;
        // SAFETY: reaps our own child, as a SIGCHLD set to SIG_IGN would.
        assert_eq!(unsafe { libc::waitpid(group, &mut status, 0) }, group);
        let members = crate::jobs::procid::group_members(group as u32);
        assert_eq!(members.len(), 1, "{members:?}");
        assert_ne!(members[0].pid, group as u32);
        drop(server);
        assert_eq!(signals_to(group), vec![libc::SIGKILL]);
        group_gone(group).await;
    }

    /// While the leader is unreaped the group is signalled as before.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_running_servers_group_is_signalled_on_drop() {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let server = super::ServerProcess::spawn(command).await.unwrap();
        let group = server.group.expect("the server leads a process group");
        drop(server);
        let signals: Vec<i32> = GROUP_SIGNALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(signalled, _)| *signalled == group)
            .map(|(_, signal)| *signal)
            .collect();
        assert_eq!(signals, vec![libc::SIGKILL]);
    }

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
                    .unwrap()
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
            let command = server_command_in(&host, &[program.to_string()], None, None).unwrap();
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
            let command = super::server_command(&super::StdioServer {
                command: vec!["server".to_string()],
                ..Default::default()
            })
            .unwrap();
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
        // The timers' own clock: what is measured is what was waited for, however slow the machine is.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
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
        tokio::time::resume();
        server.terminate().await;
    }

    /// A server that ignores both its closed stdin and SIGTERM does not hold up a close for long.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_server_that_ignores_every_request_to_stop_is_ended_soon() {
        use tokio::io::AsyncReadExt;
        let mut command = tokio::process::Command::new("sh");
        let ignores = "trap '' TERM; echo ready; while :; do sleep 1; done";
        command.args(["-c", ignores]);
        command.stdout(std::process::Stdio::piped());
        let mut server = super::ServerProcess::spawn(command).await.unwrap();
        let mut ready = [0u8; 5];
        let mut stdout = server.child.stdout.take().unwrap();
        stdout.read_exact(&mut ready).await.unwrap();
        let started = std::time::Instant::now();
        server.terminate().await;
        let took = started.elapsed();
        assert!(took >= super::TERM_GRACE, "no time to stop: {took:?}");
        // The server never ends by itself: that the close returned at all is the kill.
        assert!(took < std::time::Duration::from_secs(30), "took {took:?}");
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
        let command =
            server_command_in(&host, &["/x/server".to_string()], None, Some(spec)).unwrap();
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

/// Windows: a server runs only once it is in its job.
#[cfg(all(test, windows))]
mod job_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    thread_local! {
        static MARKER: std::cell::RefCell<PathBuf> = std::cell::RefCell::default();
        static RAN_EARLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Gives a launcher that runs time to write its file, and notes whether it did.
    fn look_for_the_marker() -> std::io::Result<()> {
        std::thread::sleep(Duration::from_secs(3));
        RAN_EARLY.set(MARKER.with_borrow(|marker| marker.exists()));
        Ok(())
    }

    fn refused() -> std::io::Result<()> {
        std::thread::sleep(Duration::from_secs(3));
        Err(std::io::Error::other("refused by the test"))
    }

    fn launcher(folder: &Path) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("C:\\Windows\\System32\\cmd.exe");
        command
            .args(["/d", "/c", "echo ran>marker & pause"])
            .current_dir(folder)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());
        command
    }

    #[tokio::test]
    async fn the_launcher_runs_only_once_it_is_in_the_job() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join("marker");
        MARKER.set(marker.clone());
        BEFORE_ASSIGNMENT.set(Some(look_for_the_marker));
        let started = ServerProcess::spawn(launcher(folder.path())).await;
        BEFORE_ASSIGNMENT.set(None);
        let _server = started.unwrap();
        assert!(
            !RAN_EARLY.get(),
            "the launcher ran before it was in the job"
        );
        let end = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            assert!(Instant::now() < end, "the launcher was not resumed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_put_in_a_job_is_an_error_and_runs_nothing() {
        let folder = tempfile::tempdir().unwrap();
        BEFORE_ASSIGNMENT.set(Some(refused));
        let started = ServerProcess::spawn(launcher(folder.path())).await;
        BEFORE_ASSIGNMENT.set(None);
        let error = started.err().expect("no server without a job");
        assert!(error.to_string().contains("job object"), "{error}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!folder.path().join("marker").exists());
    }
}

//! Process identity: a PID is only a process when its start time matches. Everything that signals a
//! process ish did not just start goes through here.

#[cfg(target_os = "linux")]
use std::fs;

/// One process as seen in a snapshot.
#[derive(Clone, Debug)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub start: u64,
    pub zombie: bool,
}

#[cfg(target_os = "linux")]
pub fn info(pid: u32) -> Option<ProcInfo> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    if rest.len() < 20 {
        return None;
    }
    Some(ProcInfo {
        pid,
        ppid: rest[1].parse().ok()?,
        pgid: rest[2].parse().ok()?,
        start: rest[19].parse().ok()?,
        // A process whose main thread alone has exited shows as `Z` and runs.
        zombie: match rest[0] {
            "Z" => super::live_thread::state(pid as i32).is_none(),
            state => state == "X",
        },
    })
}

/// macOS answers `proc_pidinfo(PROC_PIDTBSDINFO)` only about the caller's own processes (and to root): for a
/// process of another user, such as a set-uid program a job runs, the kernel refuses it (`EPERM`). Such a
/// process is described through `sysctl(KERN_PROC_PID)` instead, which answers about every process.
#[cfg(target_os = "macos")]
pub fn info(pid: u32) -> Option<ProcInfo> {
    bsd_info(pid).or_else(|| kinfo(pid))
}

/// `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_PID, pid)`: one `kinfo_proc` (648 bytes), read by its field offsets.
#[cfg(target_os = "macos")]
fn kinfo(pid: u32) -> Option<ProcInfo> {
    let mut buf = [0u8; 648];
    let mut len = buf.len();
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as libc::c_int,
    ];
    let failed = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0;
    if failed || len < buf.len() {
        return None;
    }
    kinfo_proc_info(&buf).filter(|p| p.pid == pid)
}

/// A `kinfo_proc` as [`ProcInfo`]: `kp_proc.p_starttime` (seconds at 0, microseconds at 8), `p_stat` (36: 5 is
/// a zombie), `p_pid` (40), and `kp_eproc.e_ppid` (560) and `e_pgid` (564).
#[cfg(any(target_os = "macos", test))]
fn kinfo_proc_info(buf: &[u8; 648]) -> Option<ProcInfo> {
    let i32_at = |at: usize| i32::from_ne_bytes(buf[at..at + 4].try_into().unwrap());
    let seconds = i64::from_ne_bytes(buf[0..8].try_into().unwrap());
    Some(ProcInfo {
        pid: u32::try_from(i32_at(40)).ok()?,
        ppid: u32::try_from(i32_at(560)).ok()?,
        pgid: u32::try_from(i32_at(564)).ok()?,
        start: u64::try_from(seconds).ok()? * 1_000_000 + u64::try_from(i32_at(8)).ok()?,
        zombie: buf[36] == 5,
    })
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<ProcInfo> {
    let mut b: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut b as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if n < size {
        return None;
    }
    Some(ProcInfo {
        pid,
        ppid: b.pbi_ppid,
        pgid: b.pbi_pgid,
        start: b.pbi_start_tvsec * 1_000_000 + b.pbi_start_tvusec,
        zombie: b.pbi_status == 5,
    })
}

#[cfg(target_os = "linux")]
pub fn all() -> Vec<ProcInfo> {
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                if let Some(p) = info(pid) {
                    v.push(p);
                }
            }
        }
    }
    v
}

#[cfg(target_os = "macos")]
pub fn all() -> Vec<ProcInfo> {
    let mut pids = vec![0 as libc::c_int; 8192];
    // An empty answer would say that every process has ended: a look that failed is made again.
    let mut failures = 0;
    loop {
        let n = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr() as *mut libc::c_void,
                (pids.len() * 4) as libc::c_int,
            )
        };
        if n <= 0 {
            failures += 1;
            if failures == 5 {
                return Vec::new();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        if (n as usize) < pids.len() {
            pids.truncate(n as usize);
            break;
        }
        let len = pids.len() * 2;
        pids.resize(len, 0);
    }
    pids.into_iter()
        .filter(|p| *p > 0)
        .filter_map(|p| info(p as u32))
        .collect()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn info(_pid: u32) -> Option<ProcInfo> {
    None
}
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn all() -> Vec<ProcInfo> {
    Vec::new()
}

/// A process's command line as the OS gives it: its arguments joined by spaces (Linux `/proc/<pid>/cmdline`,
/// macOS `KERN_PROCARGS2`, so both show the same text). `None` when it cannot be read.
#[cfg(target_os = "linux")]
pub(crate) fn cmdline(pid: u32) -> Option<String> {
    let b = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let s = String::from_utf8_lossy(&b).replace('\0', " ");
    Some(s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
pub(crate) fn cmdline(pid: u32) -> Option<String> {
    let mut argmax: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    let size = if ok && argmax > 0 {
        argmax as usize
    } else {
        1 << 18
    };
    let mut buf = vec![0u8; size];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    procargs2_line(&buf[..len.min(buf.len())])
}

/// Parses `KERN_PROCARGS2`: argc (int), the executable path, NUL padding, then argc NUL-terminated arguments.
#[cfg(any(target_os = "macos", test))]
fn procargs2_line(buf: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?).max(0) as usize;
    let rest = &buf[4..];
    let rest = &rest[rest.iter().position(|c| *c == 0)?..];
    let rest = &rest[rest.iter().position(|c| *c != 0)?..];
    let args: Vec<String> = rest
        .split(|c| *c == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    Some(args.join(" ").trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn cmdline(_pid: u32) -> Option<String> {
    None
}

/// Start time that identifies the process together with its PID (opaque units).
#[cfg(unix)]
pub fn start_time(pid: u32) -> Option<u64> {
    info(pid).filter(|p| !p.zombie).map(|p| p.start)
}

/// Whether the process `(pid, start)` may still run: where a survivor is decided, a process that cannot be
/// looked at (Windows: opening it is denied; Unix: the OS does not describe it, to this user or just now, yet
/// says there is such a process) counts as running.
#[cfg(unix)]
pub fn may_be_alive(pid: u32, start: u64) -> bool {
    alive_by(info(pid), start, || exists(pid))
}

/// [`may_be_alive`] from what was found: the described process when there is one, else whether there is one.
#[cfg(unix)]
fn alive_by(found: Option<ProcInfo>, start: u64, exists: impl FnOnce() -> bool) -> bool {
    match found {
        Some(p) => !p.zombie && p.start == start,
        None => exists(),
    }
}

/// Whether there is a process `pid`: `kill(pid, 0)` succeeds, or fails with anything but `ESRCH`, the answer
/// for a pid no process has (`EPERM`: a process of another user).
#[cfg(unix)]
fn exists(pid: u32) -> bool {
    pid != 0
        && pid <= i32::MAX as u32
        && (unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

/// Live members of a process group.
#[cfg(unix)]
pub fn group_members(pgid: u32) -> Vec<ProcInfo> {
    all()
        .into_iter()
        .filter(|p| p.pgid == pgid && !p.zombie)
        .collect()
}

/// What happened to a signal sent through a process identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// Delivered to the process with the recorded start time.
    Yes,
    /// The process is gone, or the PID now belongs to another process: nothing was signalled.
    Gone,
}

/// Linux >= 5.3: `pidfd_open`, read the start time, confirm through the pidfd that the process is still
/// alive (so the PID was not reused during the read), then signal through the pidfd. Elsewhere, and where
/// signals through pidfds are refused (a container's seccomp filter that denies `pidfd_send_signal`): check
/// the start time, then signal; the window between the two is documented.
#[cfg(unix)]
pub fn signal_if_same(pid: u32, start: u64, sig: i32) -> Sent {
    #[cfg(target_os = "linux")]
    if let Some(sent) = signal_through_pidfd(pid, start, sig) {
        return sent;
    }
    signal_by_number(pid, start, sig)
}

/// [`signal_if_same`] without a pidfd: a look at the process of that number, then `kill`.
#[cfg(unix)]
fn signal_by_number(pid: u32, start: u64, sig: i32) -> Sent {
    let pid = after_open(pid);
    match info(pid) {
        Some(p) if p.start == start && !p.zombie => {
            if unsafe { libc::kill(pid as libc::c_int, sig) } == 0 {
                Sent::Yes
            } else {
                Sent::Gone
            }
        }
        _ => Sent::Gone,
    }
}

/// The number to go by once a process is opened: the same one, but for a test that hands the ID
/// over between the two identity steps.
#[cfg(all(unix, not(test)))]
fn after_open(pid: u32) -> u32 {
    pid
}

#[cfg(all(unix, test))]
fn after_open(pid: u32) -> u32 {
    let handover = HANDOVERS.lock().unwrap().remove(&pid);
    handover.map_or(pid, |handover| handover())
}

/// By the ID a test signals: what ends that process and says which one has its ID from then on.
#[cfg(all(unix, test))]
static HANDOVERS: std::sync::Mutex<
    std::collections::BTreeMap<u32, Box<dyn FnOnce() -> u32 + Send>>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// `None` when there are no pidfds here or the kernel refuses signals through them.
#[cfg(target_os = "linux")]
fn signal_through_pidfd(pid: u32, start: u64, sig: i32) -> Option<Sent> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: the raw calls take no pointers; a non-negative result is a new descriptor this function owns.
    let fd = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long);
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd as i32)
    };
    let pid = after_open(pid);
    let send = |sig: i32| -> Result<(), i32> {
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd() as libc::c_long,
                sig as libc::c_long,
                0 as libc::c_long,
                0 as libc::c_long,
            )
        };
        match sent {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0)),
        }
    };
    if !info(pid).is_some_and(|p| p.start == start && !p.zombie) {
        return Some(Sent::Gone);
    }
    // The first signal (0) confirms that the process looked at is the one the pidfd holds.
    match send(0).and_then(|()| send(sig)) {
        Ok(()) => Some(Sent::Yes),
        Err(libc::ESRCH) => Some(Sent::Gone),
        Err(_) => None,
    }
}

// ───────────────────────────────── Windows ─────────────────────────────────

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    type Handle = *mut c_void;
    #[repr(C)]
    pub struct FileTime {
        pub lo: u32,
        pub hi: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        pub fn CloseHandle(h: Handle) -> i32;
        pub fn GetProcessTimes(
            h: Handle,
            c: *mut FileTime,
            e: *mut FileTime,
            k: *mut FileTime,
            u: *mut FileTime,
        ) -> i32;
        pub fn TerminateProcess(h: Handle, code: u32) -> i32;
        pub fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
        pub fn GetLastError() -> u32;
        pub fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    }
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const WAIT_TIMEOUT: u32 = 258;
    pub const ERROR_ACCESS_DENIED: u32 = 5;
    pub const QUERY_LIMITED: u32 = 0x1000;
    pub const TERMINATE: u32 = 0x0001;
    pub const STILL_ACTIVE: u32 = 259;

    pub fn creation_time(h: Handle) -> u64 {
        let mut c = FileTime { lo: 0, hi: 0 };
        let mut o = [
            FileTime { lo: 0, hi: 0 },
            FileTime { lo: 0, hi: 0 },
            FileTime { lo: 0, hi: 0 },
        ];
        unsafe { GetProcessTimes(h, &mut c, &mut o[0], &mut o[1], &mut o[2]) };
        ((c.hi as u64) << 32) | c.lo as u64
    }
}

/// What opening a process for a look (`PROCESS_QUERY_LIMITED_INFORMATION` only) finds.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Running, created at this time.
    Alive(u64),
    /// Opening it was denied (`ERROR_ACCESS_DENIED`): a process is there, but it cannot be told which.
    Denied,
    /// No running process has this pid.
    Gone,
}

#[cfg(windows)]
pub fn look(pid: u32) -> Look {
    unsafe {
        // With SYNCHRONIZE a process is running until it has fully ended (a terminated process reports its exit
        // code before it is gone); without it, until it has an exit code.
        let mut synchronized = true;
        let mut h = win::OpenProcess(win::QUERY_LIMITED | win::SYNCHRONIZE, 0, pid);
        if h.is_null() && win::GetLastError() == win::ERROR_ACCESS_DENIED {
            synchronized = false;
            h = win::OpenProcess(win::QUERY_LIMITED, 0, pid);
        }
        if h.is_null() {
            return if win::GetLastError() == win::ERROR_ACCESS_DENIED {
                Look::Denied
            } else {
                Look::Gone
            };
        }
        let alive = if synchronized {
            win::WaitForSingleObject(h, 0) == win::WAIT_TIMEOUT
        } else {
            let mut code = 0u32;
            win::GetExitCodeProcess(h, &mut code) != 0 && code == win::STILL_ACTIVE
        };
        let t = win::creation_time(h);
        win::CloseHandle(h);
        if alive {
            Look::Alive(t)
        } else {
            Look::Gone
        }
    }
}

/// The creation time of a running process that can be looked at; `None` when it is gone or opening it is
/// denied ([`look`] tells the two apart).
#[cfg(windows)]
pub fn start_time(pid: u32) -> Option<u64> {
    match look(pid) {
        Look::Alive(t) => Some(t),
        Look::Denied | Look::Gone => None,
    }
}

/// Whether the process `(pid, start)` may still run: where a survivor is decided, a process that cannot be
/// looked at (opening it is denied) counts as running.
#[cfg(windows)]
pub fn may_be_alive(pid: u32, start: u64) -> bool {
    match look(pid) {
        Look::Alive(t) => t == start,
        Look::Denied => true,
        Look::Gone => false,
    }
}

/// The creation time of the process behind `handle` (a handle with query access).
#[cfg(windows)]
pub(crate) fn handle_creation_time(handle: std::os::windows::io::RawHandle) -> u64 {
    win::creation_time(handle)
}

/// Windows: open a process handle, check its creation time, terminate through the handle.
#[cfg(windows)]
pub fn terminate_if_same(pid: u32, start: u64) -> Sent {
    unsafe {
        let h = win::OpenProcess(win::QUERY_LIMITED | win::TERMINATE, 0, pid);
        if h.is_null() {
            return Sent::Gone;
        }
        let same = win::creation_time(h) == start;
        let r = if same && win::TerminateProcess(h, 1) != 0 {
            Sent::Yes
        } else {
            Sent::Gone
        };
        win::CloseHandle(h);
        r
    }
}

#[cfg(test)]
mod tests {
    /// A process the OS does not describe to this user but says exists counts as running; one it describes is
    /// judged by its start time, and no refusal is asked about.
    #[cfg(unix)]
    #[test]
    fn a_process_that_cannot_be_looked_at_may_be_alive() {
        use super::{alive_by, ProcInfo};
        let found = |start, zombie| {
            Some(ProcInfo {
                pid: 7,
                ppid: 1,
                pgid: 7,
                start,
                zombie,
            })
        };
        let not_asked = || -> bool { panic!("the process was described") };
        assert!(alive_by(found(50, false), 50, not_asked));
        assert!(!alive_by(found(51, false), 50, not_asked));
        assert!(!alive_by(found(50, true), 50, not_asked));
        assert!(alive_by(None, 50, || true), "refused: not known to be gone");
        assert!(!alive_by(None, 50, || false), "no such process");
        // There is this process, whether or not it is described; there is none with a pid no process has.
        assert!(super::exists(std::process::id()));
        assert!(!super::exists(i32::MAX as u32));
        assert!(!super::may_be_alive(i32::MAX as u32, 1));
    }

    /// After a restart a job is ended through what was recorded of its processes. Its process ID changes
    /// hands between the two identity steps: nothing is signalled, with a pidfd and without one.
    #[cfg(unix)]
    #[test]
    fn a_process_id_that_changes_hands_before_the_check_is_not_signalled() {
        use std::process::Command;
        let sleeper = || Command::new("sleep").arg("406").spawn().unwrap();
        for way in [super::signal_if_same, super::signal_by_number] {
            let mut job = sleeper();
            let (pid, start) = (job.id(), super::start_time(job.id()).unwrap());
            // Start times count in ticks: the other one has to start in a later one.
            std::thread::sleep(std::time::Duration::from_millis(100));
            let mut other = sleeper();
            let now_has_it = other.id();
            super::HANDOVERS.lock().unwrap().insert(
                pid,
                Box::new(move || {
                    job.kill().unwrap();
                    job.wait().unwrap();
                    now_has_it
                }),
            );
            let sent = way(pid, start, libc::SIGKILL);
            // A signal that was sent ends the sleeper at once.
            std::thread::sleep(std::time::Duration::from_millis(100));
            let survived = other.try_wait().unwrap().is_none();
            let _ = other.kill();
            let _ = other.wait();
            assert_eq!(sent, super::Sent::Gone);
            assert!(survived, "the unrelated process was signalled");
        }
    }

    /// The fields of a `kinfo_proc` are read from where macOS puts them.
    #[test]
    fn a_kinfo_proc_is_read_by_its_offsets() {
        let mut b = [0u8; 648];
        b[0..8].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        b[8..12].copy_from_slice(&250_000i32.to_ne_bytes());
        b[36] = 2;
        b[40..44].copy_from_slice(&4242i32.to_ne_bytes());
        b[560..564].copy_from_slice(&17i32.to_ne_bytes());
        b[564..568].copy_from_slice(&4200i32.to_ne_bytes());
        let p = super::kinfo_proc_info(&b).unwrap();
        assert_eq!((p.pid, p.ppid, p.pgid), (4242, 17, 4200));
        assert_eq!(p.start, 1_700_000_000 * 1_000_000 + 250_000);
        assert!(!p.zombie);
        b[36] = 5;
        assert!(super::kinfo_proc_info(&b).unwrap().zombie);
    }

    /// A process of another user (`launchd`, pid 1, is root's) is described: its start time identifies it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_of_another_user_is_described() {
        let launchd = super::info(1).expect("pid 1 is described");
        assert_eq!((launchd.pid, launchd.ppid), (1, 0));
        assert!(launchd.start > 0 && !launchd.zombie);
        assert_eq!(super::kinfo(1).map(|p| p.start), Some(launchd.start));
        assert!(super::may_be_alive(1, launchd.start));
        assert!(!super::may_be_alive(1, launchd.start + 1));
    }

    #[test]
    fn procargs2_gives_the_arguments_without_the_path_or_environment() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend_from_slice(b"/bin/sleep\0\0\0\0sleep\x0030\0PATH=/bin\0");
        assert_eq!(super::procargs2_line(&b).as_deref(), Some("sleep 30"));
    }
}

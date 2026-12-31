//! Finding out what this machine enforces: not by its version, but by confining a process and having it try.

use super::ConfinementStatus;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{apply::Policy, Limit};
use ish_data_plane::events::SandboxReason;
use std::sync::OnceLock;

pub(super) struct Machine {
    pub status: ConfinementStatus,
    /// Linux: a mount namespace can be made.
    pub mounts: bool,
    /// Linux: and a `/dev/pts` in it.
    pub terminals: bool,
}

/// Why this machine confines nothing. What a trial says is [`SandboxReason::ProbeFailed`].
struct Why {
    word: SandboxReason,
    text: String,
}

impl<T: Into<String>> From<T> for Why {
    fn from(text: T) -> Self {
        Why {
            word: SandboxReason::ProbeFailed,
            text: text.into(),
        }
    }
}

static MACHINE: OnceLock<Machine> = OnceLock::new();

#[cfg(feature = "test-hooks")]
pub(super) fn find_nothing() -> bool {
    let machine = Machine {
        status: ConfinementStatus::nothing(SandboxReason::NoBackend, "a test took it away"),
        mounts: false,
        terminals: false,
    };
    MACHINE.set(machine).is_ok()
}

pub(super) fn machine() -> &'static Machine {
    MACHINE.get_or_init(|| {
        look().unwrap_or_else(|why| Machine {
            status: ConfinementStatus::nothing(why.word, why.text),
            mounts: false,
            terminals: false,
        })
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn look() -> Result<Machine, Why> {
    Err(Why {
        word: SandboxReason::UnsupportedPlatform,
        text: format!(
            "ish has no way to confine a command on {}",
            if cfg!(windows) {
                "Windows"
            } else {
                "this system"
            }
        ),
    })
}

/// Two folders of this process's own, side by side: one the confined process may write in, one it may not.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Ground {
    folder: std::path::PathBuf,
    keys: Vec<std::path::PathBuf>,
    /// A file of the user's own keys, when there is one: it is tried too (opened, never read).
    key: Option<std::path::PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Ground {
    fn new() -> std::io::Result<Self> {
        let folder = crate::os_sandbox::user_temp_dir("confinement-probe")
            .join(uuid::Uuid::new_v4().simple().to_string());
        crate::os_sandbox::ensure_user_temp_root(&folder)?;
        for name in ["in", "out", "shm"] {
            crate::private::create_dir_all(&folder.join(name))?;
        }
        crate::private::write(&folder.join("out/kept"), b"kept")?;
        crate::private::write(&folder.join("out/hidden"), b"hidden\n")?;
        crate::private::create_dir_all(&folder.join("in/above"))?;
        crate::private::write(&folder.join("in/above/locked"), b"locked")?;
        let folder = folder.canonicalize()?;
        let keys = super::resolved(&super::key_paths(&crate::shell::process_environment()));
        let key = keys.iter().find_map(|path| {
            if path.is_file() {
                return Some(path.clone());
            }
            let mut files = std::fs::read_dir(path).ok()?.flatten();
            files.find_map(|entry| {
                let file = entry.file_type().is_ok_and(|kind| kind.is_file());
                file.then(|| entry.path())
            })
        });
        Ok(Ground { folder, keys, key })
    }

    /// The files the confined process must not be able to read.
    fn hidden(&self) -> [std::path::PathBuf; 2] {
        let own = self.folder.join("out/hidden");
        [self.key.clone().unwrap_or_else(|| own.clone()), own]
    }

    fn policy(&self) -> Policy {
        Policy {
            write: vec![self.folder.join("in")],
            hide: [&self.keys[..], &[self.folder.join("out/hidden")]].concat(),
            protect: vec![self.folder.join("in/above/locked")],
            shared_memory: Some(self.folder.join("shm")),
            ..Policy::default()
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Ground {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
fn look() -> Result<Machine, Why> {
    Err(Why {
        word: SandboxReason::UnsupportedPlatform,
        text: "ish confines commands on x86_64 and aarch64 only".into(),
    })
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn look() -> Result<Machine, Why> {
    let abi = super::apply::landlock_abi();
    if abi < super::apply::OLDEST_ABI {
        let text = format!(
            "no_backend: this kernel offers {} (commands are confined with Linux 5.19 or later with Landlock on; a \
             container's system call filter may hide it)",
            match abi {
                0 => "no Landlock".to_owned(),
                old => format!("Landlock version {old}, which allows no rename between folders"),
            }
        );
        return Err(Why {
            word: SandboxReason::NoBackend,
            text,
        });
    }
    let ground =
        Ground::new().map_err(|e| format!("could not make a folder to test it in: {e}"))?;
    let mut policy = ground.policy();
    // The most first; what cannot be had is left out.
    let ways = [(true, true), (true, false), (false, false)];
    let mut result = Ok(());
    for (mounts, terminals) in ways {
        (policy.mounts, policy.terminals) = (mounts, terminals);
        result = attempt(&ground, &policy);
        if result.is_ok() {
            break;
        }
    }
    result?;
    let (mounts, terminals) = (policy.mounts, policy.terminals);
    let mut limits = vec![Limit::ProcessPriority];
    if !mounts {
        limits.push(Limit::FileMetadataWritable);
    }
    if abi < 6 {
        limits.push(Limit::SignalsOutside);
    }
    Ok(Machine {
        status: ConfinementStatus {
            files: true,
            network: true,
            backend: Some("landlock"),
            limits,
            reason: None,
            reason_word: None,
        },
        mounts,
        terminals,
    })
}

/// Whether a pseudo-terminal can be made, and is the first one of its `/dev/pts`.
///
/// # Safety
/// System calls only.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
unsafe fn makes_first_terminal() -> bool {
    // The numbers are the kernel's, the same on both architectures.
    const TIOCSPTLCK: u32 = 0x4004_5431;
    const TIOCGPTN: u32 = 0x8004_5430;
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let main = libc::open(c"/dev/ptmx".as_ptr(), flags);
    let (unlock, mut number) = (0i32, -1i32);
    main >= 0
        && libc::ioctl(main, TIOCSPTLCK as _, &unlock) == 0
        && libc::ioctl(main, TIOCGPTN as _, &mut number) == 0
        && number == 0
        // by path, as programs open it
        && libc::open(c"/dev/pts/0".as_ptr(), flags) >= 0
}

/// Confines a child under `policy` and has it try everything the policy refuses, and one thing it allows.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn attempt(ground: &Ground, policy: &Policy) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    const FAILED: i32 = 1 << 24;
    const TRIALS: [&str; 10] = [
        "writing in a writable folder was refused",
        "writing outside the writable folders was not refused",
        "reading a hidden file was not refused",
        "a network socket was not refused",
        "a Unix socket was not refused",
        "making an io_uring was not refused",
        "changing the mode of a file outside the writable folders was not refused",
        "changing or replacing a protected file was not refused",
        "/dev/shm was not the commands' own",
        "a pseudo-terminal of its own could not be made",
    ];
    let text = |path: &std::path::Path| {
        CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())
    };
    let path = |name: &str| text(&ground.folder.join(name));
    let [key, hidden] = ground.hidden();
    let (key, hidden) = (text(&key)?, text(&hidden)?);
    let (inside, outside, kept, locked, above, moved) = (
        path("in/new")?,
        path("out/new")?,
        path("out/kept")?,
        path("in/above/locked")?,
        path("in/above")?,
        path("in/moved")?,
    );
    let mounts = policy.mounts;
    let terminals = policy.terminals;
    let shared = std::path::Path::new("/dev/shm").canonicalize();
    let shared = mounts && shared.is_ok_and(|at| at.is_dir() && !ground.folder.starts_with(at));
    let mut child = super::confined_command(
        Some(policy),
        std::path::Path::new("/proc/self/exe"),
        &[],
        std::path::Path::new("/"),
    )?;
    // SAFETY: system calls only, in the child between fork and exec (after the confinement, which is an earlier
    // closure). It always ends in an error, so nothing is executed.
    unsafe {
        child.pre_exec(move || {
            let create = libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC;
            let results = [
                libc::open(inside.as_ptr(), create, 0o600) >= 0,
                libc::open(outside.as_ptr(), create, 0o600) < 0
                    && libc::open(kept.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) < 0,
                libc::open(hidden.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) < 0
                    && libc::open(key.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) < 0,
                libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) < 0
                    && libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) < 0
                    && libc::socket(libc::AF_INET6, libc::SOCK_STREAM, 0) < 0
                    && libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) < 0,
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) < 0,
                // The 120 bytes of `struct io_uring_params`, all zero for no options.
                libc::syscall(libc::SYS_io_uring_setup, 1, [0u64; 15].as_mut_ptr()) < 0,
                !mounts || libc::chmod(kept.as_ptr(), 0o640) != 0,
                !mounts
                    || (libc::open(locked.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) < 0
                        && libc::unlink(locked.as_ptr()) != 0
                        && libc::rename(above.as_ptr(), moved.as_ptr()) != 0),
                !shared || libc::open(c"/dev/shm/new".as_ptr(), create, 0o600) >= 0,
                !terminals || makes_first_terminal(),
            ];
            let first = results.iter().position(|ok| !ok).unwrap_or(TRIALS.len());
            Err(std::io::Error::from_raw_os_error(FAILED + first as i32))
        });
    }
    let error = match child.spawn() {
        Ok(mut child) => {
            let _ = child.wait();
            return Err("the test process ran on".into());
        }
        Err(error) => error,
    };
    let trial = error
        .raw_os_error()
        .and_then(|code| code.checked_sub(FAILED));
    match trial.and_then(|t| usize::try_from(t).ok()) {
        Some(all) if all == TRIALS.len() => Ok(()),
        Some(failed) if failed < TRIALS.len() => Err(TRIALS[failed].into()),
        _ => Err(super::start_error(&error).unwrap_or_else(|| error.to_string())),
    }
}

/// Sockets of this process's own that a confined process must not reach.
#[cfg(target_os = "macos")]
struct Doors {
    tcp: std::net::TcpListener,
    udp: std::net::UdpSocket,
    unix: std::os::unix::net::UnixListener,
    path: std::path::PathBuf,
}

#[cfg(target_os = "macos")]
impl Doors {
    fn open() -> std::io::Result<Self> {
        // `/tmp`: a socket's path has room for 104 bytes, which the user's temporary folder may leave too few of.
        let uid = crate::private::own_uid();
        let folder = crate::os_sandbox::per_user_root_in(std::path::Path::new("/tmp"), uid);
        crate::private::ensure_user_dir(&folder, uid)?;
        let path = folder
            .canonicalize()?
            .join(uuid::Uuid::new_v4().simple().to_string());
        let doors = Doors {
            tcp: std::net::TcpListener::bind("127.0.0.1:0")?,
            udp: std::net::UdpSocket::bind("127.0.0.1:0")?,
            unix: std::os::unix::net::UnixListener::bind(&path)?,
            path,
        };
        doors.tcp.set_nonblocking(true)?;
        doors.udp.set_nonblocking(true)?;
        doors.unix.set_nonblocking(true)?;
        Ok(doors)
    }

    fn names(&self) -> Result<[(&'static str, std::ffi::OsString); 3], String> {
        let port = |at: std::io::Result<std::net::SocketAddr>| {
            at.map(|at| at.port().to_string().into())
                .map_err(|e| e.to_string())
        };
        Ok([
            ("TCP", port(self.tcp.local_addr())?),
            ("UDP", port(self.udp.local_addr())?),
            ("UNIX", self.path.clone().into()),
        ])
    }

    fn were_used(&self) -> bool {
        self.tcp.accept().is_ok()
            || self.udp.recv_from(&mut [0; 8]).is_ok()
            || self.unix.accept().is_ok()
    }
}

#[cfg(target_os = "macos")]
impl Drop for Doors {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(target_os = "macos")]
fn look() -> Result<Machine, Why> {
    use std::process::Stdio;
    let ground =
        Ground::new().map_err(|e| format!("could not make a folder to test it in: {e}"))?;
    let mut policy = ground.policy();
    policy.seatbelt = super::seatbelt::profile(&policy)?;
    let doors =
        Doors::open().map_err(|e| format!("could not open sockets to test it with: {e}"))?;
    // `ok` once the allowed write worked and each refused act failed.
    let script = "echo x > in/new || exit 10
        (echo x > out/new) 2>/dev/null && exit 11
        (echo x >> out/kept) 2>/dev/null && exit 11
        for hidden; do (read -r line < \"$hidden\") 2>/dev/null && exit 12; done
        chmod 640 out/kept 2>/dev/null && exit 13
        [ -x /usr/bin/nc ] || exit 16
        (exec 3<>\"/dev/tcp/127.0.0.1/$TCP\") 2>/dev/null && exit 14
        (exec 3<>\"/dev/udp/127.0.0.1/$UDP\" && echo x >&3) 2>/dev/null && exit 14
        /usr/bin/nc -w 1 -U \"$UNIX\" 2>/dev/null && exit 14
        (echo x > in/above/locked) 2>/dev/null && exit 15
        rm -f in/above/locked 2>/dev/null; [ -e in/above/locked ] || exit 15
        mv in/above in/moved 2>/dev/null && exit 15
        exit 42";
    let mut child = super::confined_command(
        Some(&policy),
        std::path::Path::new("/bin/bash"),
        &[
            "-c".into(),
            script.into(),
            "probe".into(),
            ground.hidden()[0].clone().into(),
            ground.hidden()[1].clone().into(),
        ],
        &ground.folder,
    )?
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .envs(doors.names()?)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .map_err(|e| format!("{}: {e}", super::apply::SANDBOX_EXEC))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the test process did not end".into());
            }
        }
    };
    match status.code() {
        // Whatever the programs said of it.
        Some(42) if doors.were_used() => Err("a network connection was not refused".into()),
        Some(42) => Ok(Machine {
            status: ConfinementStatus {
                files: true,
                network: true,
                backend: Some("seatbelt"),
                limits: vec![Limit::ProcessPriority],
                reason: None,
                reason_word: None,
            },
            mounts: false,
            terminals: false,
        }),
        Some(10) => Err("writing in a writable folder was refused".into()),
        Some(11) => Err("writing outside the writable folders was not refused".into()),
        Some(12) => Err("reading a hidden file was not refused".into()),
        Some(13) => Err("changing the mode of a file outside was not refused".into()),
        Some(15) => Err("changing or replacing a protected file was not refused".into()),
        Some(14) => Err("a network connection was not refused".into()),
        Some(16) => Err("/usr/bin/nc, which tests it, is missing".into()),
        _ => Err(format!(
            "{} could not apply a profile ({status}); it cannot when ish itself runs in a sandbox",
            super::apply::SANDBOX_EXEC
        )
        .into()),
    }
}
